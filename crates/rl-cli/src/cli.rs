//! The clap front-end: subcommand model, argument validation, exit codes
//! and output formatting (PLAN §4.2: every feature scriptable, `--json`
//! strict mode — one JSON object on stdout, nothing else).
//!
//! ## Process shape (v0)
//!
//! One-shot: resolve the data dir → pre-checks (name, password, wallet
//! state) → [`start_core`] (`Core::start` and, where the chain can carry
//! a live side, its [`LiveDriver`] — **synchronous**, called outside any
//! runtime) → one current-thread [`Runtime`] (card decision 2026-10-29:
//! no macros, no multi-thread runtime) → `block_on` the async [`Core`]
//! calls → `Core::shutdown` exactly once (via [`CoreGuard`] — through
//! `LiveDriver::stop` when the command built a live side — whatever the
//! exit path) → exit code.
//!
//! Boundary types (`Chain`, `Params`, `Address`, …) arrive through
//! `rl-core`'s re-exports (PLAN §4.3; card P2-B4-2 contract decision).
//!
//! ## Secret discipline (AGENTS.md rule 8)
//!
//! The one-time mnemonic is shown **exactly once** in human mode with an
//! explicit "shown once" line and appears exactly once as the `mnemonic`
//! field in `--json` output. Secrets (vault password, BIP39 passphrase,
//! mnemonic words, WIF) come from a `--<name>-file` argument — a path, or
//! `-` for stdin — read into a zeroizing buffer with one trailing line ending (LF or CR LF)
//! removed, or from the inline `--<name>` form, which prints one stderr
//! warning (the value is visible to other users in the process list while
//! the command runs and sits in shell history; the inline forms are hidden
//! from `--help`). `$RL_VAULT_PASSWORD` remains the fallback for the vault
//! password only. No secret is ever echoed into output or errors (all error
//! text is user-safe `Display` text from the frozen API or this module's
//! own messages).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum, error::ErrorKind};
use rl_core::{
    Address,
    Chain,
    MetaSource,
    Params,
    api::{
        AssetBalance, AssetSendRequest, ConsolidationEmpty, ConsolidationEnd, ConsolidationPlan,
        ConsolidationProgress, ConsolidationStatus, ConsolidationTxState, Core, CoreConfig,
        CoreError, CreateWallet, Draft, FutureDirection, FutureLock, FutureParams, HistoryQuery,
        IpfsPreviews, LongLockOverride, PlanId, RestoreSource, RestoreWallet, RunId, ScriptView,
        SecretString, SendAmount, SendRequest, ServicesSettings, Snapshot, SyncPhase, TxStatus,
        TxSummary, WALLET_DAT_ONE_WALLET_WARNING, WalletInfo,
    },
    // P5-A0-2: the live side (broadcaster + SPV side + the sync/follow
    // threads) runs beside `Core` in rl-core, shared with the GUI.
    driver::{LiveDriver, broadcaster_endpoints, load_address_book},
    embedded_seeds,
    // P6-V04-F1: the read-only commands read without the data folder's lock.
    read_only::ReadOnlyWallet,
    stored_account_xpub,
};
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use tracing_subscriber::prelude::*;
use zeroize::Zeroizing;

// P6-AS6: a child of this module (it uses its private helpers).
#[path = "asset_issue.rs"]
mod asset_issue;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_VAULT: i32 = 2;
pub const EXIT_STORE: i32 = 3;
pub const EXIT_IMPORT: i32 = 4;
pub const EXIT_NOT_SYNCED: i32 = 5;

const EXIT_CODES_EPILOGUE: &str = "\
EXIT CODES
  0  ok
  1  usage error (bad arguments, missing input, a backup --out inside the
     data folder, a new password the rule refuses)
  2  vault / wrong password / Two-Factor Authentication (2FA) code / closed
     sending window (at restore-backup, a wrong password and a backup
     damaged in its header look the same)
  3  store error (I/O, no wallet, wallet or backup file already exists, runtime)
  4  import parse error (restore/import source or backup file is malformed,
     damaged, or from an early test build or a newer version)
  5  sync timed out before reaching steady state

A send that exits 3 with \"broadcast rejected\" was refused by two network
peers and nothing was recorded: read the reason first; never retry it blindly.

A send that exits 3 with \"may still go through\" kept its payment:
check history first.";

/// P6-F005 (finding 005): the custom fee-rate ceiling in sat/vB — the
/// GUI form's limit. A `--fee-rate` above it is a usage error (exit 1)
/// before Core starts; Core refuses the rate at draft time and
/// `set_settings` validates the stored row with the same rule. P6-V06
/// (finding 068 item 2): Core's one definition, never a copy.
const MAX_FEE_RATE_SAT_PER_VB: u32 = rl_core::api::FEE_RATE_MAX_SAT_PER_VB;

/// P6-F005 (finding 005): the miner-fee sanity bound — 1 RTM (100 000 000
/// sat). A draft whose miner fee is above it is refused (exit 1, before
/// confirm, nothing broadcast) unless the command carries
/// `--allow-high-fee`.
const MAX_MINER_FEE_SATS: u64 = rl_core::amount::COIN;

// ---------------------------------------------------------------------------
// command model

#[derive(Parser)]
#[command(
    name = "rl-cli",
    version,
    about = "raptor-lite-cli: scriptable front-end for the raptor-lite wallet (PLAN §4.2)",
    after_help = EXIT_CODES_EPILOGUE
)]
pub struct Cli {
    /// Data directory (default: `$RL_DATA_DIR`, else
    /// `%APPDATA%\RaptorLite` on Windows, else
    /// `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`).
    #[arg(long, global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    /// Network (canonical names: `main` for mainnet, `regtest`).
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = Network::Mainnet,
        value_name = "NET"
    )]
    pub network: Network,

    /// P2P peer endpoints for `send`'s broadcast, comma-separated
    /// `host:port` — the first two peers receive the tx and the third is
    /// asked for the relay echo, so pass at least three (regtest: any
    /// three of the harness's node P2P ports, from `regtest-env.json`).
    #[arg(
        long,
        global = true,
        // Exactly one raw value per occurrence: the comma list splits via
        // value_delimiter; repeat `--connect` to append more endpoints.
        num_args = 1,
        value_delimiter = ',',
        value_name = "HOST:PORT[,...]",
        value_parser = parse_endpoint
    )]
    pub connect: Option<Vec<(String, u16)>>,

    /// SOCKS5 proxy URL (`socks5://host:port`) — every connection goes
    /// through it (PLAN §5.3): Electrum, the online services (price,
    /// update check, IPFS preview) and every P2P peer connection
    /// (P4F-12). Fail closed: with a proxy set, no command connects
    /// direct — a bad or unreachable proxy is a command error.
    #[arg(long, global = true, value_name = "SOCKS5_URL")]
    pub socks5: Option<String>,

    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Create a new wallet; the mnemonic is printed exactly once.
    Create(CreateArgs),
    /// Restore a wallet from a dumpwallet file, WIF, mnemonic words or xpub.
    Restore(RestoreArgs),
    /// Import a WIF key file (first non-comment line) into the wallet.
    Import(ImportArgs),
    /// Back up the wallet to a new encrypted backup file (asks the
    /// password, and the code when Two-Factor Authentication (2FA) is on; never
    /// overwrites a file).
    Backup(BackupArgs),
    /// Restore a backup file made by `backup` (or the app) as a new wallet.
    RestoreBackup(RestoreBackupArgs),
    /// Print a fresh receive address (next unused external).
    Address(AddressArgs),
    /// Print the wallet's account xpub (v0 shortcut — see help epilogue).
    Xpub(XpubArgs),
    /// Print the CLI version (no runtime; used by the BENCH cold-start line).
    Version(VersionArgs),
    // v1 (card P3-B4-4): live-chain commands over the rl-core runtime.
    /// Run until the wallet is synced, printing progress as it goes.
    Sync(SyncArgs),
    /// Print the RTM balances (confirmed / unconfirmed / future-locked /
    /// maturing rewards).
    Balance(BalanceArgs),
    /// List per-asset holdings (id, name, decimals, amount, unique ranges).
    Assets(AssetsArgs),
    /// Asset operations (spec 06): `asset send` drafts an asset transfer
    /// (the verified-metadata gate, PLAN §6.8), shows it, then confirms
    /// (`--yes` or at the prompt) and broadcasts, like `send`.
    Asset(AssetArgs),
    /// Print the wallet's transaction history.
    History(HistoryArgs),
    /// Print the next unused receive address (v1 name; `address` stays).
    Receive(ReceiveArgs),
    /// Draft a spend, show it, then confirm (`--yes` or at the prompt) and
    /// broadcast.
    Send(SendArgs),
    /// Move every imported coin into a fresh address of the HD account
    /// (Fable F11, PLAN §6.1): show the draft, confirm (`--yes` or at the
    /// prompt), broadcast. Offered, never automatic.
    Sweep(SweepArgs),
    /// Input consolidation (finding 039): combine every coin under
    /// `--below` into a few large ones, paid to one of this wallet's own
    /// addresses. Prints the plan and sends nothing; with `--yes` it signs
    /// and sends one round: the coins it can combine now. When some of the
    /// new outputs are still under `--below` it says so at the end: wait
    /// for its transactions to confirm (usually 1 block), then run it
    /// again. Ctrl-C stops it. Exit 0 when every transaction was sent,
    /// else 3.
    Consolidate(ConsolidateArgs),
    /// Future (type-7) operations (P4-B1-2): `future send` drafts a future
    /// (spork-22 special fee, unlock rule) exactly like `send`; `future
    /// list` prints the wallet's future locks with the unlock countdown.
    Future(FutureArgs),
    /// Print tip, chainlock state, sync progress and live finality modes.
    Status(StatusArgs),
    /// Print connected peers, slot limit and /16-subnet diversity.
    Peers(PeersArgs),
    // Outbound services (P4-B4-2, PLAN §6.10).
    /// Print the raptoreum fiat price (CoinGecko; "—" when off or failed).
    Price(PriceArgs),
    /// Print the latest release (GitHub; nothing is ever downloaded).
    UpdateCheck(UpdateCheckArgs),
    /// Manage outbound-service settings (`services set <name> on|off|ask`).
    Services(ServicesArgs),
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Wallet name (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// BIP39 passphrase from a file (or `-` for stdin); one trailing
    /// line ending (LF or CR LF) is removed.
    #[arg(long, value_name = "PATH")]
    pub passphrase_file: Option<PathBuf>,
    /// Optional BIP39 passphrase.
    #[arg(long, hide = true, value_name = "PP")]
    pub passphrase: Option<String>,
    /// Strict JSON output (one object on stdout, nothing else).
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
#[command(group = clap::ArgGroup::new("source").required(true).multiple(false))]
pub struct RestoreArgs {
    /// Wallet name (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// BIP39 passphrase from a file (or `-` for stdin); one trailing
    /// line ending (LF or CR LF) is removed (applies to `--words` / `--words-file`).
    #[arg(long, value_name = "PATH")]
    pub passphrase_file: Option<PathBuf>,
    /// BIP39 passphrase (applies to `--words`).
    #[arg(long, hide = true, value_name = "PP")]
    pub passphrase: Option<String>,
    /// A `dumpwallet` file (spec 13 format).
    #[arg(long, group = "source", value_name = "PATH")]
    pub file: Option<PathBuf>,
    /// A WIF private key from a file (or `-` for stdin); one trailing
    /// line ending (LF or CR LF) is removed.
    #[arg(long, group = "source", value_name = "PATH")]
    pub wif_file: Option<PathBuf>,
    /// An inline WIF private key.
    #[arg(long, hide = true, group = "source", value_name = "WIF")]
    pub wif: Option<String>,
    /// BIP39 mnemonic words (12-24, space-separated) from a file (or `-`
    /// for stdin); one trailing line ending (LF or CR LF) is removed.
    #[arg(long, group = "source", value_name = "PATH")]
    pub words_file: Option<PathBuf>,
    /// Inline BIP39 mnemonic words (12-24, space-separated).
    #[arg(long, hide = true, group = "source", value_name = "WORDS")]
    pub words: Option<String>,
    /// An inline account xpub (watch-only).
    #[arg(long, group = "source", value_name = "XPUB")]
    pub xpub: Option<String>,
    /// A Core `wallet.dat` file: its keys are imported into the restored
    /// wallet (plain or encrypted; P7-W2).
    #[arg(
        long,
        group = "source",
        value_name = "PATH",
        help = format!(
            "A Core `wallet.dat` file: its keys are imported into the restored wallet (plain or encrypted). \
             {WALLET_DAT_ONE_WALLET_WARNING}"
        )
    )]
    pub wallet_dat: Option<PathBuf>,
    /// The `wallet.dat` file's own passphrase (Core's lock on it — NOT the
    /// vault password) from a file (or `-` for stdin); one trailing line
    /// ending (LF or CR LF) is removed. Keeps the secret off the command
    /// line; `$RL_WALLET_DAT_PASSWORD` remains the last fallback (the
    /// vault password has one, so this does too).
    #[arg(long, value_name = "PATH")]
    pub wallet_dat_password_file: Option<PathBuf>,
    /// Restore birthday month (Fable 016, D3): `YYYY-MM` — the wallet's
    /// earliest known activity month, same meaning as the GUI's restore
    /// month picker: the restore scans from the newest checkpoint at or
    /// below the day before that month (omitted = full history, genesis).
    #[arg(long, value_name = "YYYY-MM")]
    pub birthday: Option<String>,
    /// Fast restore (P4-A1-3): after restoring, drive startup-to-steady
    /// with the verified-Electrum fast path — the scan takes its txs from
    /// an Electrum server's proven history instead of a full P2P range
    /// scan, and falls back to the P2P scan when the server can't prove
    /// them (nothing the server said is then kept).
    #[arg(long)]
    pub fast: bool,
    /// Override the curated Electrum servers for `--fast`: comma-separated
    /// `host:port` (repeatable; port 50002 selects TLS, 50001 plain TCP).
    #[arg(
        long,
        num_args = 1,
        value_delimiter = ',',
        value_parser = parse_electrum_server,
        value_name = "HOST:PORT[,...]"
    )]
    pub electrum: Vec<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Wallet name (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// WIF file (or `-` for stdin): the first non-comment line's first
    /// token is the WIF.
    #[arg(value_name = "WIF_FILE")]
    pub wif_file: PathBuf,
    /// Fast import (P6-X63a), as `restore --fast`: after importing, drive
    /// startup-to-steady with the verified-Electrum fast path — the scan
    /// takes the key's txs from an Electrum server's proven history instead
    /// of a full P2P range scan, and falls back to the P2P scan when the
    /// server can't prove them (nothing the server said is then kept).
    #[arg(long)]
    pub fast: bool,
    /// Override the curated Electrum servers for `--fast`: comma-separated
    /// `host:port` (repeatable; port 50002 selects TLS, 50001 plain TCP).
    #[arg(
        long,
        num_args = 1,
        value_delimiter = ',',
        value_parser = parse_electrum_server,
        value_name = "HOST:PORT[,...]"
    )]
    pub electrum: Vec<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// P6-X09 (finding 209): `backup --out <FILE>` — the encrypted wallet-file
/// backup (`Core::backup_wallet`, format version 2), the same file the
/// app's Tools → Back up writes.
#[derive(Args, Debug)]
pub struct BackupArgs {
    /// The new backup file. It must not exist yet: an existing file is
    /// never overwritten (exit 3). It must be outside the data directory,
    /// where the wallet itself lives (also where a link puts the wallet's
    /// folder): a path inside it is refused first (exit 1), whether or not
    /// a file is there. Keep the file private: its
    /// vault is locked with the wallet password, but its addresses, labels
    /// and history are readable.
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback. Asked for every backup.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// P6-X09 (finding 209): `restore-backup --file <FILE> --name <NAME>` —
/// restores a backup file as a new wallet (`Core::restore_backup`). The
/// wallet comes up locked; the next command that unlocks it asks the code
/// when two-step unlock was on in the backup.
#[derive(Args, Debug)]
pub struct RestoreBackupArgs {
    /// The backup file (made by `backup` or the app's Tools → Back up).
    #[arg(long, value_name = "FILE")]
    pub file: PathBuf,
    /// Name of the restored wallet (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// The backup's password (the wallet password when the backup was
    /// made) from a file (or `-` for stdin); one trailing line ending (LF
    /// or CR LF) is removed. `$RL_VAULT_PASSWORD` remains the last
    /// fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// The backup's password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AddressArgs {
    /// Address-book label to attach to the returned address.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password: unlocks the keychain first (required for
    /// imported-key wallets; a wrong password exits 2).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct XpubArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct VersionArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

// v1 (card P3-B4-4) argument sets ------------------------------------------

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// Stop after this duration even if not synced (e.g. `30s`, `5m`).
    /// Without it, `sync` runs until steady state.
    #[arg(long, value_name = "DUR", value_parser = parse_timeout)]
    pub timeout: Option<Duration>,
    /// Keep following new tips after steady state (P4-A4-1): the
    /// steady-state pump runs every 5 s — a peer announcing a new tip
    /// re-syncs headers, the scan continues from the last scanned
    /// height, one mempool step runs — until Ctrl-C or `--follow-secs`.
    #[arg(long)]
    pub follow: bool,
    /// With `--follow`: stop following after this many seconds (default:
    /// run until Ctrl-C).
    #[arg(long, value_name = "SECS")]
    pub follow_secs: Option<u64>,
    /// Turn verified-Electrum asset metadata resolution on (P4F-5
    /// decision 1): after the scan and mempool phases — and in each
    /// steady round — every held asset without a verified metadata row
    /// is resolved from the configured servers. A failure is a warning,
    /// never an exit; an asset retries at most every 10 minutes.
    #[arg(long)]
    pub electrum: bool,
    /// Override the curated Electrum servers for `--electrum`:
    /// comma-separated `host:port` (repeatable; port 50002 selects TLS,
    /// 50001 plain TCP).
    #[arg(
        long,
        num_args = 1,
        value_delimiter = ',',
        value_parser = parse_electrum_server,
        value_name = "HOST:PORT[,...]"
    )]
    pub electrum_server: Vec<String>,
    /// Strict JSON output (one object at the end, nothing before).
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct BalanceArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// `assets`: per-asset holdings (spec 06) — one row per held asset.
#[derive(Args, Debug)]
pub struct AssetsArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct HistoryArgs {
    /// Only entries with timestamp >= this (Unix seconds, inclusive).
    #[arg(long, value_name = "SECS")]
    pub from: Option<i64>,
    /// Only entries with timestamp <= this (Unix seconds, inclusive).
    #[arg(long, value_name = "SECS")]
    pub to: Option<i64>,
    /// Only entries with this label.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Only entries for this asset id (base RTM: omit).
    #[arg(long, value_name = "ASSET")]
    pub asset: Option<String>,
    /// Cap on returned rows.
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ReceiveArgs {
    /// Address-book label to attach to the returned address.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password: unlocks the keychain first (required for
    /// imported-key wallets; a wrong password exits 2).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct SendArgs {
    /// Destination address.
    #[arg(value_name = "TO")]
    pub to: String,
    /// Amount in satoshi (0.5 RTM = 50000000).
    #[arg(value_name = "AMOUNT_SATS")]
    pub amount_sats: u64,
    /// Fee included (P6-M4b): AMOUNT_SATS is the TOTAL sent — payment plus
    /// miner fee — and the fee comes out of the recipient's output (the
    /// recipient gets AMOUNT_SATS − fee), so the round number you typed is
    /// what leaves the wallet (the ledger stays clean for human eyes).
    /// Refused with a future wrapper (the futures special fee would sit on
    /// top of the total); a recipient share below dust is a typed error.
    #[arg(long)]
    pub fee_included: bool,
    /// Label to attach to the destination.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Custom fee rate in sat/vB (max 1,000; presets: Minimum 1, the
    /// default, and Priority 2); default: the wallet's setting or the
    /// Minimum preset.
    #[arg(long, value_name = "SATS_PER_VB")]
    pub fee_rate: Option<u32>,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`). Required: building the
    /// draft and confirming both need the unlocked keychain.
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// The `asset` command group (P4-B3-2, spec 06 §6.8).
#[derive(Args, Debug)]
pub struct AssetArgs {
    #[command(subcommand)]
    pub kind: AssetAction,
}

/// `asset <action>`: `send` drafts an asset transfer (P4-B3-2, spec 06
/// §6.8); `resolve` runs the metadata ladder for one id now (P4F-5
/// decision 2); `create`, `mint` and `owned` issue this wallet's own
/// assets (P6-AS6).
#[derive(Subcommand, Debug)]
pub enum AssetAction {
    /// Create an asset: draft it, show the review (the network's creation
    /// fee, the maximum supply, the owner and where mints go), then
    /// confirm (`--yes` or at the prompt) and broadcast. It makes no
    /// tokens yet: mint it once it is in a block. Run `sync` first (the
    /// fee comes from the network).
    Create(asset_issue::AssetCreateArgs),
    /// Mint an asset this wallet owns: sync, draft the next mint, show
    /// the review (mint n of N, the target, the fee), then confirm and
    /// broadcast.
    Mint(asset_issue::AssetMintArgs),
    /// List the assets this wallet owns (can mint), with the mints used
    /// and the supply.
    Owned(asset_issue::AssetOwnedArgs),
    /// Draft an asset transfer, show it, then confirm (`--yes` or at the
    /// prompt) and broadcast. Fungible: `--amount` in the asset's units;
    /// unique: `--unique-id N ...` names the ids and the amount must
    /// equal their count. The fee is RTM-funded (asset outputs carry 0
    /// RTM); the asset's decimals must be verified (PLAN §6.8).
    Send(AssetSendArgs),
    /// Resolve one asset's metadata now (P4F-5 decision 2): run the
    /// Electrum rung once against the configured servers — held headers
    /// and the checkpoint anchor when the chain store exists, the height
    /// derived from the tx itself — and cache the result. Works with
    /// `sync --electrum` off (this command turns it on for its own run);
    /// no vault needed.
    Resolve(AssetResolveArgs),
}

#[derive(Args, Debug)]
pub struct AssetSendArgs {
    /// The asset id (the creating NewAsset txid, 64 hex chars).
    #[arg(long, value_name = "ID")]
    pub asset: String,
    /// Destination address.
    #[arg(long, value_name = "ADDR")]
    pub to: String,
    /// Amount in the asset's units (a plain decimal, e.g. `1.5`). For a
    /// unique send it must equal the number of `--unique-id`s.
    #[arg(long, value_name = "UNITS")]
    pub amount: String,
    /// A unique id to send (repeatable; unique assets only).
    #[arg(long, value_name = "N")]
    pub unique_id: Vec<u64>,
    /// Custom fee rate in sat/vB (max 1,000; presets: Minimum 1, the
    /// default, and Priority 2); default: the wallet's setting or the
    /// Minimum preset.
    #[arg(long, value_name = "SATS_PER_VB")]
    pub fee_rate: Option<u32>,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`). Required: building the
    /// draft and confirming both need the unlocked keychain.
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AssetResolveArgs {
    /// The asset id (the creating NewAsset txid, 64 hex chars).
    #[arg(value_name = "ID")]
    pub asset: String,
    /// Override the curated Electrum servers: comma-separated `host:port`
    /// (repeatable; port 50002 selects TLS, 50001 plain TCP).
    #[arg(
        long,
        num_args = 1,
        value_delimiter = ',',
        value_parser = parse_electrum_server,
        value_name = "HOST:PORT[,...]"
    )]
    pub electrum_server: Vec<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct SweepArgs {
    /// Target the internal (change) chain. Default: a fresh external
    /// (receive) address.
    #[arg(long)]
    pub to_internal: bool,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005): many imported inputs at the max rate
    /// can push the fee past it.
    #[arg(long)]
    pub allow_high_fee: bool,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`). Required: building the
    /// draft and confirming both need the unlocked keys.
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// `consolidate` (P6-V25, finding 039; consolidation spec §4's V25 row).
#[derive(Args, Debug)]
pub struct ConsolidateArgs {
    /// Combine every coin worth less than this many satoshi (200 RTM =
    /// 20000000000). Only confirmed coins a send could spend count; a coin
    /// that costs more to spend than it holds is left out.
    #[arg(long, value_name = "SATS")]
    pub below: u64,
    /// Pay the combined coins to this address, one of this wallet's own.
    /// Default: the wallet's first receive address.
    #[arg(long, value_name = "ADDR", conflicts_with = "unused")]
    pub to: Option<String>,
    /// Pay the combined coins to the address Receive shows (the lowest
    /// unused one) instead of the first address.
    #[arg(long)]
    pub unused: bool,
    /// Custom fee rate in sat/vB (max 1,000; presets: Minimum 1, the
    /// default, and Priority 2); default: the wallet's setting or the
    /// Minimum preset.
    #[arg(long, value_name = "SATS_PER_VB")]
    pub fee_rate: Option<u32>,
    /// Allow a run whose miner fees (all its transactions together) exceed
    /// the 1 RTM (100000000 sat) sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`). Required: the plan and
    /// the signing both need the unlocked keys.
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Sign this run's transactions now and send them (without it the
    /// plan is printed and nothing is signed or sent).
    #[arg(long)]
    pub yes: bool,
    /// Machine-readable output: one strict JSON object per line (the plan,
    /// each progress change, the end).
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct FutureArgs {
    #[command(subcommand)]
    pub kind: FutureKind,
}

#[derive(Subcommand, Debug)]
pub enum FutureKind {
    /// Draft a future send (type-7 lock), show it, then confirm
    /// (`--yes` or at the prompt) and broadcast. The special network fee
    /// comes from spork 22 (the live value is 100 RTM) and is shown on
    /// top of the miner fee before the confirm.
    Send(FutureSendArgs),
    /// List the wallet's future locks with the unlock countdown
    /// (`queries::futures` at the current tip; a lock is spendable when
    /// either trigger has fired).
    List(FutureListArgs),
}

#[derive(Args, Debug)]
pub struct FutureSendArgs {
    /// Destination address (P2PKH or P2SH).
    #[arg(long, value_name = "ADDR")]
    pub to: String,
    /// Amount in satoshi (0.5 RTM = 50000000).
    #[arg(long, value_name = "SAT")]
    pub amount: u64,
    /// Unlock after this many blocks (the maturity trigger): 0..=i32::MAX
    /// (a bigger count would wrap negative and DISABLE the trigger —
    /// finding 003). At least one of `--after-blocks` / `--after-time`
    /// is required.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(0..=i32::MAX as i64))]
    pub after_blocks: Option<u32>,
    /// Unlock after this much time has passed (the lock-time trigger, in
    /// seconds): the value is an instant — Unix seconds, or an ISO-8601
    /// date/time, naive values read as UTC (`2026-12-01T12:00:00Z`,
    /// `2026-12-01 12:00`, `2026-12-01`) — converted to a DURATION
    /// against the current time. Core counts from the confirming
    /// block's time, so the coin unlocks a few minutes AFTER that date.
    /// An instant in the past is refused. At least one of
    /// `--after-blocks` / `--after-time` is required.
    #[arg(long, value_name = "UNIX|ISO8601")]
    pub after_time: Option<String>,
    /// Allow a lock-time trigger over one year (31 536 000 s) or a
    /// maturity trigger over 262 800 blocks (P4F-1). With
    /// `--allow-very-long-lock` (both flags), triggers over ten years
    /// (315 360 000 s / 2 628 000 blocks) are allowed too.
    #[arg(long)]
    pub allow_long_lock: bool,
    /// WITH `--allow-long-lock`: allow triggers over ten years (P4F-1).
    /// Alone it is a usage error — the tiers stack, so the ten-year tier
    /// always implies the one-year tier.
    #[arg(long)]
    pub allow_very_long_lock: bool,
    /// Label to attach to the destination.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Custom fee rate in sat/vB (max 1,000; presets: Minimum 1, the
    /// default, and Priority 2) for the MINER fee; default: the wallet's
    /// setting or the Minimum preset. The special future fee is
    /// fixed by spork 22 and cannot be overridden.
    #[arg(long, value_name = "SATS_PER_VB")]
    pub fee_rate: Option<u32>,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`). Required: building the
    /// draft and confirming both need the unlocked keychain.
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct FutureListArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct PeersArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

// Outbound services (P4-B4-2, PLAN §6.10).

#[derive(Args, Debug)]
pub struct PriceArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct UpdateCheckArgs {
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ServicesArgs {
    #[command(subcommand)]
    pub action: ServicesAction,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum ServicesAction {
    /// Set a service toggle. Names: `fiat-price`, `update-check`,
    /// `ipfs-previews`; values `on`/`off` (`ask` only for ipfs-previews —
    /// it makes the GUI ask on first open).
    Set {
        /// The service (`fiat-price | update-check | ipfs-previews`).
        name: String,
        /// The new value (`on | off | ask`).
        value: String,
    },
}

/// The two Raptoreum chains — mirrors `rl_core::Chain` (re-exported by
/// `rl-core`; PLAN §4.3) so clap can name them; values map 1:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Network {
    /// Raptoreum mainnet (canonical name `main`).
    #[value(alias = "main")]
    Mainnet,
    /// Raptoreum regtest (canonical name `regtest`).
    Regtest,
}

impl Network {
    /// The `rl-primitives` chain (re-exported by `rl-core`).
    pub fn chain(self) -> Chain {
        match self {
            Network::Mainnet => Chain::Mainnet,
            Network::Regtest => Chain::Regtest,
        }
    }

    /// Canonical chain name (== `Chain::name()`).
    pub fn chain_name(self) -> &'static str {
        self.chain().name()
    }
}

// ---------------------------------------------------------------------------
// entry point

/// Parse, dispatch and exit. Clap argument errors exit 1 (not clap's
/// default 2 — the card's exit-code contract); `--help`/`--version` exit 0.
pub fn run() -> ExitCode {
    install_stderr_tracing();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                e.exit();
            }
            let _ = e.print();
            return ExitCode::from(EXIT_USAGE as u8);
        }
    };
    ExitCode::from(dispatch(&cli) as u8)
}

/// P5-A0-F1: the one tracing subscriber the CLI installs. The live driver
/// logs a failed startup phase (`LiveDriver::spawn_startup`) and its
/// per-round pump failures through `tracing`; before P5-A0-2 those were
/// `eprintln!` lines, and with no subscriber they go nowhere — a failed
/// startup phase printed nothing on stderr. A minimal fmt layer at warn
/// level on stderr restores the line: stdout (including strict `--json`)
/// stays byte-identical, and stderr carries a line only when the driver
/// actually fails something. Fable 028a (P5-FX-028a) adds [`WarnCapture`]
/// beside it: the same events are recorded so `sync --json` can report
/// the last phase error in the object itself. `try_init`, never a panic:
/// an already-set subscriber (embedding or test contexts) wins.
fn install_stderr_tracing() {
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .finish();
    let _ = subscriber.with(WarnCapture).try_init();
}

/// Fable 028a: the last warn-or-above message seen in this process. The
/// live driver logs every failed startup phase there (the "live driver:
/// startup: <err> (retrying in <gap>s)" backoff line, P5-FX-017c), so
/// for `sync` this is the last phase error — captured here so the
/// strict `--json` object carries it on every exit, not only on stderr
/// where a polling loop may never look.
static LAST_WARN: Mutex<Option<String>> = Mutex::new(None);

/// Fable 028a: records the `message` field of every warn-or-above event
/// into [`LAST_WARN`]. Installed beside the stderr fmt layer in
/// [`install_stderr_tracing`] — the registry's WARN level cap means the
/// capture sees exactly the events the operator sees on stderr.
struct WarnCapture;

/// Records a single event's `message` field into a string.
struct MessageWriter<'w> {
    out: &'w mut String,
}

impl tracing::field::Visit for MessageWriter<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.out.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.out.push_str(&format!("{value:?}"));
        }
    }

    fn record_error(
        &mut self,
        field: &tracing::field::Field,
        value: &(dyn std::error::Error + 'static),
    ) {
        if field.name() == "message" {
            self.out.push_str(&value.to_string());
        }
    }
}

impl<S> tracing_subscriber::layer::Layer<S> for WarnCapture
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        record_warn_event(event);
    }
}

/// Extract an event's `message` field and store it in [`LAST_WARN`]
/// (Fable 028a). Factored out of the layer so a test can drive it without
/// a subscriber. Events without a message field are skipped so they
/// cannot clobber the last real error.
fn record_warn_event(event: &tracing::Event<'_>) {
    let mut msg = String::new();
    event.record(&mut MessageWriter { out: &mut msg });
    if msg.is_empty() {
        return;
    }
    if let Ok(mut slot) = LAST_WARN.lock() {
        *slot = Some(msg);
    }
}

/// Fable 028a: take the last captured phase error (the sync object's
/// `phase_error`). `take`, not peek: each `sync` is its own process, and
/// a later command in the same process must not inherit an old error.
fn take_last_warn() -> Option<String> {
    LAST_WARN.lock().ok().and_then(|mut slot| slot.take())
}

fn dispatch(cli: &Cli) -> i32 {
    match &cli.cmd {
        Cmd::Version(a) => cmd_version(a.json),
        Cmd::Xpub(a) => cmd_xpub(cli, a),
        Cmd::Address(a) => cmd_address(cli, a),
        Cmd::Create(a) => cmd_create(cli, a),
        Cmd::Restore(a) => cmd_restore(cli, a),
        Cmd::Import(a) => cmd_import(cli, a),
        // P6-X09 (finding 209): the encrypted wallet-file backup.
        Cmd::Backup(a) => cmd_backup(cli, a),
        Cmd::RestoreBackup(a) => cmd_restore_backup(cli, a),
        // v1 (card P3-B4-4).
        Cmd::Sync(a) => cmd_sync(cli, a),
        Cmd::Balance(a) => cmd_balance(cli, a),
        Cmd::Assets(a) => cmd_assets(cli, a),
        Cmd::Asset(a) => match &a.kind {
            AssetAction::Create(c) => asset_issue::cmd_asset_create(cli, c),
            AssetAction::Mint(m) => asset_issue::cmd_asset_mint(cli, m),
            AssetAction::Owned(o) => asset_issue::cmd_asset_owned(cli, o),
            AssetAction::Resolve(r) => cmd_asset_resolve(cli, r),
            AssetAction::Send(s) => cmd_asset_send(cli, s),
        },
        Cmd::History(a) => cmd_history(cli, a),
        Cmd::Receive(a) => cmd_receive(cli, a),
        Cmd::Send(a) => cmd_send(cli, a),
        Cmd::Sweep(a) => cmd_sweep(cli, a),
        Cmd::Consolidate(a) => cmd_consolidate(cli, a),
        Cmd::Future(a) => match &a.kind {
            FutureKind::Send(s) => cmd_future_send(cli, s),
            FutureKind::List(l) => cmd_future_list(cli, l),
        },
        Cmd::Status(a) => cmd_status(cli, a),
        Cmd::Peers(a) => cmd_peers(cli, a),
        // Outbound services (P4-B4-2).
        Cmd::Price(a) => cmd_price(cli, a),
        Cmd::UpdateCheck(a) => cmd_update_check(cli, a),
        Cmd::Services(a) => cmd_services(cli, a),
    }
}

// ---------------------------------------------------------------------------
// shared plumbing

/// A non-empty environment variable value, if set.
fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.is_empty())
}

/// Default data dir (PLAN §4.6, Fable 021 item 3): the flag, then rl-core's
/// single shared resolver — a non-empty `$RL_DATA_DIR`, then
/// `%APPDATA%\RaptorLite` on Windows, then `$XDG_DATA_HOME/raptorlite`, then
/// `~/.local/share/raptorlite`.
fn resolve_data_dir(flag: &Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = flag {
        if p.as_os_str().is_empty() {
            return Err("empty --data-dir".into());
        }
        return Ok(p.clone());
    }
    rl_core::data_dir::resolve_data_dir().map_err(|e| format!("{e} — use --data-dir"))
}

/// Wallet-name rules: delegates to Core's single validator
/// ([`rl_core::wallet_name_error`]) so the CLI and the GUI share one rule
/// set and can never drift (Fable 015/021): 1–64 characters (at most
/// [`rl_core::MAX_WALLET_NAME_BYTES`] bytes), no control character, no
/// `< > : " / \ | ? *`, no leading `.`, no trailing space or dot, and never
/// a Windows reserved device name.
fn validate_name(name: &str) -> Result<(), String> {
    match rl_core::wallet_name_error(name) {
        Some(e) => Err(e.message().to_string()),
        None => Ok(()),
    }
}

/// Read a secret from `path` into a zeroizing buffer: `-` reads stdin to
/// EOF, anything else a file. A leading UTF-8 BOM and one trailing line
/// ending (LF or CR LF) are removed — nothing else: inner and leading
/// spaces stay (a passphrase may contain them, Fable 003). Empty after
/// that and non-UTF-8 are errors. The buffer is wiped when it drops
/// (AGENTS.md rule 8 — P6-W2, P3 Fable F4).
fn read_secret_file(path: &Path) -> Result<Zeroizing<String>, String> {
    let mut raw: Zeroizing<Vec<u8>> = if path == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading the secret from stdin: {e}"))?;
        Zeroizing::new(buf)
    } else {
        Zeroizing::new(
            fs::read(path).map_err(|e| format!("reading secret file {}: {e}", path.display()))?,
        )
    };
    // A leading UTF-8 BOM (PowerShell 5.1 `-Encoding utf8`) is not part of
    // the secret, then exactly ONE trailing line ending — LF, or the
    // Windows CR LF — is removed. Nothing more: an inner CR (`x\r\r\n` →
    // `x\r`) or surrounding spaces stay.
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        raw.drain(..3);
    }
    if raw.ends_with(b"\r\n") {
        let n = raw.len();
        raw.truncate(n - 2);
    } else if raw.last() == Some(&b'\n') {
        raw.pop();
    }
    if raw.is_empty() {
        let where_ = if path == Path::new("-") {
            "stdin".to_string()
        } else {
            path.display().to_string()
        };
        return Err(format!(
            "no secret in {where_} (empty after removing the BOM and trailing line ending)"
        ));
    }
    let s = String::from_utf8(raw.to_vec()).map_err(|_| {
        format!(
            "secret file {} is not valid UTF-8",
            if path == Path::new("-") {
                "stdin".to_string()
            } else {
                path.display().to_string()
            }
        )
    })?;
    Ok(Zeroizing::new(s))
}

/// One stderr warning per inline secret flag: the value rides on the
/// command line (shell history, `/proc/<pid>/cmdline` for the process's
/// life) and is visible to other users. The file/stdin form is the safe
/// route.
fn warn_inline_secret(flag: &str, file_flag: &str) {
    eprintln!("warning: {flag} is visible to other users in the process list; use {file_flag}");
}

/// Resolve one optional secret: its `--<name>-file` (a path, or `-` for
/// stdin) first, then the inline flag (one stderr warning — it sits on the
/// command line), then nothing. Both given: the file form wins. `None`
/// means the secret was not supplied (optional secrets stay optional).
fn resolve_secret(
    inline: Option<&str>,
    file: Option<&Path>,
    flag: &str,
    file_flag: &str,
) -> Result<Option<Zeroizing<String>>, String> {
    let inline = inline.map(str::trim).filter(|s| !s.is_empty());
    if inline.is_some() {
        warn_inline_secret(flag, file_flag);
    }
    if let Some(p) = file {
        return Ok(Some(read_secret_file(p)?));
    }
    Ok(inline.map(|v| Zeroizing::new(v.to_string())))
}

/// The vault password value (`--password-file` first, then `--password`,
/// then `$RL_VAULT_PASSWORD`). The returned `Zeroizing` string is consumed
/// by the API call as a `SecretString` — it is never echoed.
fn vault_password(
    cli_value: Option<&str>,
    file: Option<&Path>,
) -> Result<Zeroizing<String>, String> {
    match vault_password_opt(cli_value, file)? {
        Some(p) => Ok(p),
        None => Err(
            "no vault password supplied: use --password-file, --password or set RL_VAULT_PASSWORD"
                .into(),
        ),
    }
}

/// `vault_password` for the commands where the password is OPTIONAL
/// (`address` / `receive`: an HD wallet works while locked): same
/// resolution, `None` when nothing was supplied. A `--password-file` read
/// error is still a hard error — a missing file is not "no password".
fn vault_password_opt(
    cli_value: Option<&str>,
    file: Option<&Path>,
) -> Result<Option<Zeroizing<String>>, String> {
    let inline = cli_value.map(str::trim).filter(|p| !p.is_empty());
    if inline.is_some() {
        warn_inline_secret("--password", "--password-file");
    }
    if let Some(p) = file {
        return Ok(Some(read_secret_file(p)?));
    }
    if let Some(p) = inline {
        return Ok(Some(Zeroizing::new(p.to_string())));
    }
    Ok(env_nonempty("RL_VAULT_PASSWORD").map(Zeroizing::new))
}

/// P7-W2: the `wallet.dat` file's OWN passphrase (Core's lock on that
/// file — NOT the new wallet's vault password). Comes the same way the
/// vault password does: `--wallet-dat-password-file` (a path, or `-` for
/// stdin), then `$RL_WALLET_DAT_PASSWORD` — the vault password already
/// has an environment variable, so this one carries the same pattern.
/// Never an argument (it would sit on the command line). Optional: a
/// plain file needs nothing, and an encrypted file without one is
/// refused with the typed "it needs a password" before any KDF round.
/// A file read error is a hard error — a missing file is not "no
/// password".
fn wallet_dat_password(file: Option<&Path>) -> Result<Option<Zeroizing<String>>, String> {
    if let Some(p) = file {
        return Ok(Some(read_secret_file(p)?));
    }
    Ok(env_nonempty("RL_WALLET_DAT_PASSWORD").map(Zeroizing::new))
}

/// Which wallet files exist (B4-1 allows at most one per data dir).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalletState {
    None,
    One,
    Many,
}

fn wallet_state(data_dir: &Path, chain: &str) -> WalletState {
    match wallet_files(data_dir, chain).len() {
        0 => WalletState::None,
        1 => WalletState::One,
        _ => WalletState::Many,
    }
}

/// Wallet `.sqlite` files in the data dir (sidecar `-wal`/`-shm` files are
/// excluded by the extension filter), sorted for determinism. A missing or
/// unreadable directory yields an empty list — callers report "no wallet".
///
/// Plain filesystem listing for the "wallet already exists" precheck
/// (moved out of the deleted store-file scanner, card P2-B4-F — it is
/// filesystem code, not crypto).
fn wallet_files(data_dir: &Path, chain: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(data_dir.join(chain).join("wallets")) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".sqlite") {
            out.push(entry.path());
        }
    }
    out.sort();
    out
}

/// Value parser for one `--connect` entry: a `host:port` endpoint. Clap
/// splits the comma list via `value_delimiter`, so this sees one entry
/// (bad input is a clap usage error — exit 1, like every other
/// malformed flag).
fn parse_endpoint(raw: &str) -> Result<(String, u16), String> {
    let part = raw.trim();
    let (host, port) = part
        .rsplit_once(':')
        .ok_or_else(|| format!("`{raw}` is not host:port"))?;
    let host = host.trim();
    if host.is_empty() {
        return Err(format!("`{raw}` has an empty host"));
    }
    let port: u16 = port
        .trim()
        .parse()
        .map_err(|_| format!("`{raw}` has an invalid port"))?;
    Ok((host.to_string(), port))
}

/// One `--electrum` entry (P4-A1-3): validated as `host:port` (bad input
/// is a clap usage error — exit 1, like `--connect`) and kept as the raw
/// string; the port selects TLS (50002) or plain TCP (50001) when
/// `rl-core` builds the endpoint in the scan phase.
fn parse_electrum_server(raw: &str) -> Result<String, String> {
    parse_endpoint(raw)?;
    Ok(raw.trim().to_string())
}

/// The curated Electrum servers behind `restore --fast` (P4-A1-3 decision
/// 4): Raptoreum's two ElectrumX hosts on the TLS port. P6-V15 (finding
/// 023): the one list lives in rl-core, shared with the GUI's prefilled box.
use rl_core::CURATED_ELECTRUM_SERVERS;

/// The Electrum servers `--fast` turns on (P4-A1-3 decision 4): the curated
/// list, or the `--electrum` overrides when given. Empty without `--fast`
/// (`--electrum` alone changes nothing). P6-X63a: `restore --fast` and
/// `import --fast` both take their servers from here, so the two can't
/// drift apart.
fn fast_electrum_servers(fast: bool, overrides: &[String]) -> Vec<String> {
    if !fast {
        Vec::new()
    } else if overrides.is_empty() {
        CURATED_ELECTRUM_SERVERS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        overrides.to_vec()
    }
}

/// Start a `Core` for `data_dir`/`network` (frozen `Core::start(cfg)`) and,
/// where the chain can carry a live side, its [`LiveDriver`] (P5-A0-2):
/// `LiveDriver::start` picks the broadcaster endpoints exactly as before
/// (`connect` alone, else the address-book tiers plus the embedded seeds),
/// resolves `--socks5` up front (fail closed, P4F-12), wires the
/// broadcaster and the SPV side, and owns the sync/follow threads.
///
/// Called **outside** any tokio runtime (card decision 2026-10-29, kept by
/// the driver): the production `LiveNet` builds its own runtime inside
/// `start`, so this must not be entered from within a runtime context.
///
/// A command that does NOT drive the live side and has no endpoints at all
/// (regtest without `--connect` and an empty address book — the chain has
/// no embedded seeds) cannot build a side: `LiveNet` errors there. Such a
/// command starts the `Core` alone (no broadcaster, no side) and gets back
/// `None` for the driver — the offline shape of those commands before
/// P5-A0-2. `sync` / `restore --fast` never take that path: a missing side
/// there is an error, as before.
fn start_core(
    data_dir: &Path,
    network: Network,
    live_side: bool,
    electrum: Option<&[String]>,
    socks5: Option<&str>,
    connect: Option<Vec<(String, u16)>>,
) -> Result<(Core, Option<LiveDriver>), CoreError> {
    let chain = network.chain();
    let cfg = CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: chain,
        peer_limit: 8,
        socks5: socks5.map(str::to_string),
        // P4-A1-3: `restore --fast` (and, P6-X63a, `import --fast`) turns
        // the verified-Electrum fast restore on with its servers; every
        // other command leaves it off.
        electrum_enabled: electrum.is_some_and(|s| !s.is_empty()),
        electrum_servers: electrum.map(<[String]>::to_vec).unwrap_or_default(),
        paranoid: false,
    };
    if !live_side {
        let book = load_address_book(data_dir, chain);
        let endpoints = broadcaster_endpoints(chain, &connect, &book);
        if endpoints.is_empty() && embedded_seeds(chain).is_empty() {
            // P4F-12: resolve `--socks5` once, up front — fail closed —
            // even when nothing ends up connecting through it.
            if let Some(url) = socks5 {
                rl_core::socks5_addr(url)?;
            }
            return Ok((Core::start(cfg)?, None));
        }
    }
    let (core, driver) = LiveDriver::start(cfg, connect)?;
    Ok((core, Some(driver)))
}

/// Owns a started [`Core`], its current-thread [`Runtime`] and — when the
/// command built a live side — its [`LiveDriver`] (P5-A0-2).
///
/// Card decision 2026-10-29: one `tokio::runtime::Builder::new_current_thread()`
/// runtime per CLI process, driving the async `Core` surface via `block_on`
/// (no macros, no multi-thread runtime). The guard shuts the core down
/// exactly once — `Core::shutdown` is consuming — on whatever exit path the
/// command takes, so the DB WAL is flushed on both success and failure.
///
/// With a driver present the shutdown goes through [`LiveDriver::stop`]:
/// it sets both threads' stop flag, joins each (bounded, 5 s) and *then*
/// shuts the core down — the join-before-shutdown ordering the old inline
/// startup thread needed, now owned by the driver. A sideless command
/// (`start_core` returned `None`) shuts the core down on the guard's own
/// runtime, as before.
struct CoreGuard {
    core: Option<Core>,
    driver: Option<LiveDriver>,
    rt: Runtime,
}

impl CoreGuard {
    fn new(core: Core, driver: Option<LiveDriver>) -> Result<Self, String> {
        let rt = Builder::new_current_thread()
            // IO and timers must be enabled (current-thread runtimes come
            // with both off): the `send` broadcast dials peers via the
            // `rl_p2p` transport, which does TCP connect + timeout inside
            // `block_on` (P3-B4-9: first live `send` panicked "timers are
            // disabled", then "IO is disabled"; sync never dialed peers
            // from this runtime, so it stayed latent).
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
        Ok(Self {
            core: Some(core),
            driver,
            rt,
        })
    }

    /// Run one operation on the guard's runtime. Fails with a typed error
    /// (never a panic) if the core is already gone — unreachable in
    /// practice: the `Core` is `take`n only in this guard's `drop`, after
    /// every use.
    fn run<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        F: FnOnce(&Core, &Runtime) -> T,
    {
        let core = self
            .core
            .as_ref()
            .ok_or_else(|| CoreError::Other("core is no longer available".to_string()))?;
        Ok(f(core, &self.rt))
    }

    /// The command's [`LiveDriver`] (present for `sync` and
    /// `restore --fast`; `None` for the sideless offline commands).
    fn driver(&self) -> Option<&LiveDriver> {
        self.driver.as_ref()
    }
}

impl Drop for CoreGuard {
    fn drop(&mut self) {
        if let Some(core) = self.core.take() {
            match self.driver.take() {
                // Join the live threads (bounded), then shut the core
                // down — the driver owns the runtime for the shutdown.
                Some(driver) => driver.stop(core),
                // Sideless: shut the core down on the guard's own runtime.
                None => {
                    // `shutdown` consumes the runtime; a panic inside it would
                    // surface at process exit regardless.
                    self.rt.block_on(core.shutdown());
                }
            }
        }
    }
}

/// Map a [`CoreError`] to its exit code. `importing` flips `Other` — B4-1
/// maps importer/key-parse errors to `Other` — to exit 4; only safe for
/// restore/import, whose pre-checks already ruled out the other `Other`
/// sources (bad name, existing wallet).
///
/// P6-X09 (finding 209): a new password the rule refuses (`WeakPassword`,
/// from create, restore and import) is a usage error (1), not a store
/// error: nothing touched the store, and a script that retries on 3 must
/// not loop on a password that can never pass.
fn core_exit_code(e: &CoreError, importing: bool) -> i32 {
    match e {
        CoreError::WeakPassword(_) => EXIT_USAGE,
        CoreError::WrongPassword | CoreError::WalletLocked => EXIT_VAULT,
        CoreError::Other(_) if importing => EXIT_IMPORT,
        _ => EXIT_STORE,
    }
}

/// One strict JSON object on stdout (nothing else — the suite asserts this).
fn print_json_line(v: &Value) {
    match serde_json::to_string(v) {
        Ok(s) => println!("{s}"),
        // A `Value` cannot fail to serialize; keep the typed fallback so
        // library code never panics here.
        Err(_) => eprintln!("error: internal JSON serialization failure"),
    }
}

/// Report an error (human: one line on stderr; json: strict object on
/// stdout) and return its exit code.
fn report_error(msg: &str, json: bool, code: i32) -> i32 {
    if json {
        print_json_line(&json!({ "ok": false, "code": code, "error": msg }));
    } else {
        eprintln!("error: {msg}");
    }
    code
}

/// Report a failed [`start_core`]. P6-V04-F1 (finding 012 item 4): a command
/// that writes takes the data folder's lock, so while the GUI or
/// `sync --follow` holds it the start is `AlreadyRunning` and nothing has
/// been opened or written. That refusal also goes to stderr in `--json` mode
/// (beside the strict JSON error object on stdout), so a script that only
/// reads stderr still sees why the command stopped.
fn report_start_error(e: &CoreError, json: bool, code: i32) -> i32 {
    if json && matches!(e, CoreError::AlreadyRunning) {
        eprintln!("error: {e}");
    }
    report_error(&e.to_string(), json, code)
}

/// P6-V04-F1 (finding 012 item 4): the read-only commands (`balance`,
/// `history`, `assets`, `future list`, `status`, `peers`) open the wallet
/// SQLite read-only through [`ReadOnlyWallet`] and never take the data
/// folder's lock, so they answer while the GUI or `sync --follow` runs.
/// They dial nothing; `--socks5` is still checked up front (P4F-12: fail
/// closed on a bad proxy URL, as every command does). Errors are reported
/// here; the `Err` carries the exit code.
fn open_read_only(cli: &Cli, json: bool) -> Result<ReadOnlyWallet, i32> {
    let data_dir =
        resolve_data_dir(&cli.data_dir).map_err(|m| report_error(&m, json, EXIT_USAGE))?;
    if let Some(url) = cli.socks5.as_deref() {
        rl_core::socks5_addr(url)
            .map_err(|e| report_error(&e.to_string(), json, v1_exit_code(&e)))?;
    }
    ReadOnlyWallet::open(&data_dir, cli.network.chain())
        .map_err(|e| report_error(&e.to_string(), json, v1_exit_code(&e)))
}

/// P6-F005 (finding 005): `--fee-rate` above the ceiling — the refusal
/// text. The caller reports it with `EXIT_USAGE` (exit 1) before Core
/// starts, so nothing is drafted or broadcast.
fn fee_rate_refusal(rate: u32) -> String {
    // P6-V06: the limit and the presets are Core's constants (no copies).
    // P6-V06-F2: the limit keeps its thousands separator ("1,000").
    let [minimum, priority] = rl_core::api::FEE_PRESETS_SAT_PER_VB;
    let max = rl_core::amount::group_digits(u64::from(MAX_FEE_RATE_SAT_PER_VB));
    format!(
        "fee rate {rate} sat/vB is above the max of {max} sat/vB (the presets are minimum \
         {minimum}, priority {priority} — Minimum is the default); lower --fee-rate"
    )
}

/// P6-F005 (finding 005): the miner-fee sanity bound. `Ok` when the
/// draft's miner fee is within 1 RTM (`MAX_MINER_FEE_SATS`) or the
/// command carries `--allow-high-fee`; otherwise the refusal text, which
/// the caller reports with `EXIT_USAGE` (nothing is confirmed or
/// broadcast).
fn check_miner_fee(draft: &Draft, allow_high_fee: bool) -> Result<(), String> {
    check_fee_bound(draft.miner_fee_sats, allow_high_fee)
}

/// The bound behind [`check_miner_fee`], for any miner fee in satoshi
/// (`consolidate` passes the fees of the round it sends, P6-V25, P6-X44).
fn check_fee_bound(miner_fee_sats: u64, allow_high_fee: bool) -> Result<(), String> {
    if allow_high_fee || miner_fee_sats <= MAX_MINER_FEE_SATS {
        return Ok(());
    }
    Err(format!(
        "miner fee {miner_fee_sats} sat exceeds the 1 RTM ({MAX_MINER_FEE_SATS} sat) sanity \
         bound; rerun with --allow-high-fee to accept it"
    ))
}

/// The result's JSON value: ONE shape for every restore source (P7-W2:
/// `--wallet-dat` renders exactly like `--file` — the dat restore adds no
/// fields of its own, only its one-wallet warning rides in `warnings`).
fn wallet_result_json(info: &WalletInfo) -> Value {
    json!({
        "ok": true,
        "name": info.name,
        "created_at": info.created_at,
        "mnemonic": info.words.as_ref().map(|w| w.join(" ")),
        "xpub": info.xpub,
        "warnings": info.warnings,
    })
}

/// The one create/restore/import result, both modes.
///
/// `kind` is the human-mode verb (`created` / `restored` / `imported`).
/// Human mode: the one-time mnemonic is displayed **exactly once** — the
/// explicit "shown once" line followed by the single words line (the
/// assert_cmd suite counts the words in the process stdout to enforce it,
/// complementing B4-1's in-crate unit test). `--json`: the `mnemonic` field
/// appears exactly once in the single JSON object (the words themselves on
/// create; `null` on restore/import — words are never re-shown).
fn print_wallet_result(kind: &str, info: &WalletInfo, json: bool) {
    let words = info.words.as_ref().map(|w| w.join(" "));
    if json {
        print_json_line(&wallet_result_json(info));
        return;
    }
    println!("wallet {kind}: {}", info.name);
    // Restore warning lines (card P3-H10, decision 2): e.g. "Core
    // reported account 1 missing", "2 P2SH scripts not restored (v0 has
    // no P2SH)". Never present on create.
    for w in &info.warnings {
        println!("{w}");
    }
    if let Some(w) = words {
        println!("the mnemonic is shown once - store it safely, it will not be shown again:");
        println!("{w}");
    }
    if let Some(x) = &info.xpub {
        println!("xpub: {x}");
    }
}

// ---------------------------------------------------------------------------
// commands

fn cmd_version(json: bool) -> i32 {
    let v = env!("CARGO_PKG_VERSION");
    if json {
        print_json_line(&json!({ "ok": true, "name": "rl-cli", "version": v }));
    } else {
        println!("rl-cli {v}");
    }
    EXIT_OK
}

fn cmd_xpub(cli: &Cli, a: &XpubArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    // v0 read through the rl-core helper (B4-1's single-wallet scan + WAL
    // aware `WalletDb::open`, typed errors): a store SQLite rejects as
    // malformed fails closed with exit 3, like every other command (B4-R
    // F1 — the P2-B4-2 byte scanner served an xpub from such a store with
    // exit 0).
    match stored_account_xpub(&data_dir, cli.network.chain()) {
        Ok(Some(x)) => {
            if a.json {
                print_json_line(&json!({ "ok": true, "xpub": x }));
            } else {
                println!("{x}");
            }
            EXIT_OK
        }
        // No xpub row (WIF-only wallet) — same message and exit as before.
        Ok(None) => report_error(
            "no xpub stored (WIF-imported wallets have no HD xpub)",
            a.json,
            EXIT_STORE,
        ),
        Err(e) => report_error(&e.to_string(), a.json, EXIT_STORE),
    }
}

/// Extract the WIF from a file: first non-empty, non-comment line, first
/// whitespace-separated token (Core `dumpwallet`/`importwallet` line
/// format: `<WIF> <date> [label=..] [reserve=1] # addr=..`).
fn wif_from_file(path: &Path) -> Result<String, WifFileError> {
    // `-` reads the WIF from stdin (P6-W2): one trailing line ending (LF or CR LF) removed.
    let text = if path == Path::new("-") {
        let mut buf = String::new();
        std::io::stdin()
            .lock()
            .read_to_string(&mut buf)
            .map_err(WifFileError::Io)?;
        buf
    } else {
        fs::read_to_string(path).map_err(WifFileError::Io)?
    };
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        return t
            .split_whitespace()
            .next()
            .map(str::to_string)
            .ok_or(WifFileError::NoWif);
    }
    Err(WifFileError::NoWif)
}

#[derive(Debug)]
enum WifFileError {
    Io(std::io::Error),
    NoWif,
}

fn cmd_import(cli: &Cli, a: &ImportArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if wallet_state(&data_dir, cli.network.chain_name()) != WalletState::None {
        return report_error(
            "a wallet already exists in this data directory (v0: one wallet per data dir)",
            a.json,
            EXIT_STORE,
        );
    }
    let wif_src = if a.wif_file == Path::new("-") {
        "stdin".to_string()
    } else {
        a.wif_file.display().to_string()
    };
    let wif = match wif_from_file(&a.wif_file) {
        Ok(w) => w,
        Err(WifFileError::Io(e)) => {
            return report_error(
                &format!("failed to read WIF from {wif_src}: {e}"),
                a.json,
                EXIT_STORE,
            );
        }
        Err(WifFileError::NoWif) => {
            return report_error(
                &format!("no WIF line found in {wif_src}"),
                a.json,
                EXIT_IMPORT,
            );
        }
    };
    // P6-X63a: `--fast` mirrors `restore --fast` — the same servers (the
    // curated list or `--electrum`), the live side driven, `--socks5`
    // riding along, and the same drive to steady state below.
    let electrum_servers = fast_electrum_servers(a.fast, &a.electrum);
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        a.fast, // only `--fast` drives the live side (like `restore --fast`)
        a.fast.then_some(electrum_servers.as_slice()),
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, core_exit_code(&e, true)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = RestoreWallet {
        name: a.name.clone(),
        password,
        source: RestoreSource::Wif(wif),
        // P5-C1-1 decision 4: v0's CLI restore carries no user date
        // (full-history birthday, as before).
        birthday: None,
    };
    match guard
        .run(|c, rt| rt.block_on(c.restore_wallet(req)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("imported", &info, a.json);
            // P6-X63a: as `restore --fast` — keep driving until steady
            // state; the scan phase runs the Electrum fast path (with the
            // P2P fallback) and persists the verified resume point.
            if a.fast {
                drive_to_steady(&guard, a.json, None, true)
            } else {
                EXIT_OK
            }
        }
        Err(e) => report_error(&e.to_string(), a.json, core_exit_code(&e, true)),
    }
}

/// P6-X09 (finding 209): the exit code of a `backup` / `restore-backup`
/// refusal. A file that is no backup, was changed or damaged, was made by
/// an early test build (format version 1) or by a newer version is a
/// malformed restore source (4, like a bad dumpwallet file); a wrong
/// password and the two-step unlock answers are vault answers (2); a file
/// or wallet that is already there, I/O and the rest are store errors (3).
/// P6-X29 (delta a3 F1): a target inside the data directory is a usage
/// error (1), like an `--out` without a file name.
fn backup_exit_code(e: &CoreError) -> i32 {
    match e {
        CoreError::BackupDamaged | CoreError::BackupOldFormat | CoreError::BackupTooNew => {
            EXIT_IMPORT
        }
        CoreError::BackupInDataFolder => EXIT_USAGE,
        _ => v1_exit_code(e),
    }
}

/// P6-X09: a wrong password at `restore-backup`, in plain words (Core's
/// own "wrong password" does not say which password is meant). P6-X29
/// (delta a3 GPT F7): a backup damaged in its header fails the same
/// check, so the text names both.
const BACKUP_WRONG_PASSWORD: &str = "wrong password, or the backup file is damaged: enter the wallet password the backup was made with";

/// P6-X29 (delta a3 F1): `backup --out` inside the data directory. A
/// second `*.sqlite` there would stop every later command ("multiple
/// wallet files"); any other file has no business there either. No path.
const BACKUP_IN_DATA_DIR: &str =
    "the backup can't go in the data directory: choose a folder outside it";

/// P6-X09 (finding 209): `backup --out <FILE>`, the CLI side of the app's
/// Tools → Back up. `Core::backup_wallet` writes a new backup file (format
/// version 2, ADR-0005), never over an existing one, and asks the password
/// — and the code when two-step unlock is on — every time, also for a
/// wallet that is unlocked. The code comes like the unlock's
/// ([`second_factor_code`]: `--code`, `$RL_2FA_CODE`, a prompt at a
/// terminal, else an error, never a wait) and goes only to Core. No path
/// appears in any output or error (finding 065). P6-X29: an `--out` inside
/// the data directory is refused (1) before the password is read; P6-X51:
/// also one in the wallets or chain folder when that is a link to another
/// place (Core's one rule, `rl_core::in_data_folder`).
fn cmd_backup(cli: &Cli, a: &BackupArgs) -> i32 {
    // Before any secret is read or any core starts: an `--out` without a
    // file name, inside the data directory, or one that is already there,
    // is refused at once. Core checks all three again, and its final move
    // never replaces a file.
    if a.out.file_name().is_none() {
        return report_error("Choose a file name for the backup.", a.json, EXIT_USAGE);
    }
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if rl_core::in_data_folder(&a.out, &data_dir) {
        return report_error(BACKUP_IN_DATA_DIR, a.json, EXIT_USAGE);
    }
    if fs::symlink_metadata(&a.out).is_ok() {
        return report_error(&CoreError::BackupFileExists.to_string(), a.json, EXIT_STORE);
    }
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // Kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    match wallet_state(&data_dir, cli.network.chain_name()) {
        WalletState::None => {
            return report_error(
                "no wallet in this data directory: run `create` or `restore` first",
                a.json,
                EXIT_STORE,
            );
        }
        WalletState::Many => {
            return report_error(
                "multiple wallet files found (v0: one wallet per data dir)",
                a.json,
                EXIT_STORE,
            );
        }
        WalletState::One => {}
    }
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let backup = |pw: SecretString, code: Option<SecretString>| {
        guard
            .run(|c, rt| rt.block_on(c.backup_wallet(a.out.clone(), pw, code)))
            .flatten()
    };
    let code_or_fail =
        || second_factor_code(a.code.as_deref()).map_err(|m| report_error(&m, a.json, EXIT_VAULT));
    // Core's lock-status hint says whether two-step unlock is on: then the
    // code is fetched first. If the hint is off but the vault asks for it
    // (the vault is what counts), it is fetched the same way and the
    // backup runs once more — as `unlock_wallet` does.
    let hint = guard
        .run(|c, _rt| c.lock_status().second_factor)
        .unwrap_or(false);
    let result = if hint {
        match code_or_fail() {
            Ok(code) => backup(password, Some(code)),
            Err(exit) => return exit,
        }
    } else {
        match backup(password.clone(), None) {
            Err(CoreError::SecondFactorRequired) => match code_or_fail() {
                Ok(code) => backup(password, Some(code)),
                Err(exit) => return exit,
            },
            other => other,
        }
    };
    match result {
        Ok(info) => {
            if a.json {
                print_json_line(&json!({
                    "ok": true,
                    "wallet": info.wallet_name,
                    "bytes": info.bytes,
                }));
            } else {
                println!(
                    "backup written: wallet {}, {} bytes",
                    info.wallet_name, info.bytes
                );
                println!(
                    "keep the file private: its addresses, labels and history are readable without the password"
                );
            }
            EXIT_OK
        }
        Err(CoreError::BackupInDataFolder) => report_error(BACKUP_IN_DATA_DIR, a.json, EXIT_USAGE),
        Err(e) => report_error(&unlock_error_message(&e), a.json, backup_exit_code(&e)),
    }
}

/// P6-X09 (finding 209): `restore-backup --file <FILE> --name <NAME>`.
/// `Core::restore_backup` authenticates the whole file with the password
/// before it writes a byte, then places the wallet, which comes up locked.
/// Refusals, each in plain words with no path: a wrong password (2; the
/// text says "or the backup file is damaged", since a damaged header fails
/// the same check, P6-X29); a file that is no backup or was changed (4); a backup from an early test
/// build (4, "make a new one"); one from a newer version (4); a wallet
/// already in this data directory (3, checked before Core starts, like
/// `restore`).
fn cmd_restore_backup(cli: &Cli, a: &RestoreBackupArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // Kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if wallet_state(&data_dir, cli.network.chain_name()) != WalletState::None {
        return report_error(
            "a wallet already exists in this data directory (v0: one wallet per data dir)",
            a.json,
            EXIT_STORE,
        );
    }
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    match guard
        .run(|c, rt| rt.block_on(c.restore_backup(a.file.clone(), a.name.clone(), password)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("restored from backup", &info, a.json);
            EXIT_OK
        }
        Err(e) => {
            let msg = match e {
                CoreError::WrongPassword => BACKUP_WRONG_PASSWORD.to_string(),
                _ => e.to_string(),
            };
            report_error(&msg, a.json, backup_exit_code(&e))
        }
    }
}

fn cmd_create(cli: &Cli, a: &CreateArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    // P6-W2: the passphrase also comes from `--passphrase-file` (or stdin).
    let passphrase = match resolve_secret(
        a.passphrase.as_deref(),
        a.passphrase_file.as_deref(),
        "--passphrase",
        "--passphrase-file",
    ) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if wallet_state(&data_dir, cli.network.chain_name()) != WalletState::None {
        return report_error(
            "a wallet already exists in this data directory (v0: one wallet per data dir)",
            a.json,
            EXIT_STORE,
        );
    }
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = CreateWallet {
        name: a.name.clone(),
        password,
        // P6-W2: `Zeroizing<String>` IS the api's `SecretString` — no copy.
        passphrase,
    };
    match guard
        .run(|c, rt| rt.block_on(c.create_wallet(req)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("created", &info, a.json);
            EXIT_OK
        }
        Err(e) => report_error(&e.to_string(), a.json, core_exit_code(&e, false)),
    }
}

/// Fable 016 (D3): parse `--birthday YYYY-MM` to the unix seconds the
/// GUI's restore month picker sends (onboarding decision 3): the
/// midnight of the day before that month's first day — a restore may
/// not hold funds older than its claimed month, and the scan covers
/// from the newest checkpoint at or below it (`checkpoint_at_or_below`).
/// Returns `None` on any format error (the caller reports usage).
fn parse_birthday_month(s: &str) -> Option<i64> {
    let (y, m) = s.split_once('-')?;
    let y: i32 = y.parse().ok()?;
    let m: i32 = m.parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    // Days since the civil epoch (Hinnant's civil-from-days — the same
    // algorithm onboarding_restore::days_from_civil uses).
    let days = |y: i64, m: i64, d: i64| {
        let y = y - i64::from(m <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    };
    let first = days(i64::from(y), i64::from(m), 1);
    Some(first * 86_400 - 86_400)
}

fn cmd_restore(cli: &Cli, a: &RestoreArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if wallet_state(&data_dir, cli.network.chain_name()) != WalletState::None {
        return report_error(
            "a wallet already exists in this data directory (v0: one wallet per data dir)",
            a.json,
            EXIT_STORE,
        );
    }
    // Fable 016 (D3): `--birthday YYYY-MM` — same meaning as the GUI's
    // month picker (the midnight before that month); omitted = full
    // history, as before. Checked before any core starts.
    let birthday = if let Some(s) = &a.birthday {
        match parse_birthday_month(s) {
            Some(b) => Some(b),
            None => {
                return report_error(
                    &format!("invalid --birthday {s} (expected YYYY-MM, month 1-12)"),
                    a.json,
                    EXIT_USAGE,
                );
            }
        }
    } else {
        None
    };
    // P6-W2: the words, WIF and passphrase also come from their
    // `--*-file` forms (or stdin `-`) — resolved before any core starts.
    let mut words = match resolve_secret(
        a.words.as_deref(),
        a.words_file.as_deref(),
        "--words",
        "--words-file",
    ) {
        Ok(w) => w,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let mut wif = match resolve_secret(
        a.wif.as_deref(),
        a.wif_file.as_deref(),
        "--wif",
        "--wif-file",
    ) {
        Ok(w) => w,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let passphrase = match resolve_secret(
        a.passphrase.as_deref(),
        a.passphrase_file.as_deref(),
        "--passphrase",
        "--passphrase-file",
    ) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    // P7-W2: the `wallet.dat` file's OWN passphrase (Core's, not the
    // vault's) — the same way the vault password comes in, resolved
    // before any core starts.
    let dat_password = match wallet_dat_password(a.wallet_dat_password_file.as_deref()) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    // Exactly one source flag is guaranteed by the clap source group; all
    // six reach B4-1's `restore_wallet`.
    let source = if let Some(p) = &a.file {
        RestoreSource::DumpFile(p.clone())
    } else if let Some(w) = wif.take() {
        // `RestoreSource` holds plain strings (frozen api shape): copy out,
        // the zeroizing buffer wipes on drop.
        RestoreSource::Wif(w.as_str().to_string())
    } else if let Some(w) = words.take() {
        RestoreSource::Mnemonic {
            words: w.as_str().to_string(),
            passphrase,
        }
    } else if let Some(x) = &a.xpub {
        RestoreSource::Xpub(x.clone())
    } else if let Some(p) = &a.wallet_dat {
        // P7-W2: a Core `wallet.dat` — the file itself, plain or
        // encrypted. `RestoreSource` holds plain strings (frozen api
        // shape): copy out; the zeroizing buffer wipes on drop.
        let password = dat_password.map(|p| SecretString::new(p.as_str().to_string()));
        RestoreSource::WalletDat {
            path: p.clone(),
            password,
        }
    } else {
        // Unreachable (the clap group requires exactly one) — defensive
        // typed error rather than a panic.
        return report_error(
            "exactly one of --file, --wif-file, --wif, --words-file, --words, --xpub, \
             --wallet-dat is required",
            a.json,
            EXIT_USAGE,
        );
    };
    // P4-A1-3 decision 4: `--fast` enables the verified-Electrum fast
    // restore with the curated servers (or the `--electrum` overrides),
    // routes the connections through `--socks5`, and drives the live side
    // so the scan phase (and its Electrum fast path) actually runs.
    let electrum_servers = fast_electrum_servers(a.fast, &a.electrum);
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        a.fast, // only `--fast` drives the live side (like `sync`)
        a.fast.then_some(electrum_servers.as_slice()),
        cli.socks5.as_deref(), // P4F-8: rides along for every command
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, core_exit_code(&e, true)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = RestoreWallet {
        name: a.name.clone(),
        password,
        source,
        // Fable 016 (D3): parsed and validated above (`--birthday`).
        birthday,
    };
    match guard
        .run(|c, rt| rt.block_on(c.restore_wallet(req)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("restored", &info, a.json);
            // P4-A1-3 decision 4: `--fast` keeps driving until steady
            // state — the scan phase runs the Electrum fast path (with
            // the P2P fallback) and persists the verified resume point.
            if a.fast {
                drive_to_steady(&guard, a.json, None, true)
            } else {
                EXIT_OK
            }
        }
        Err(e) => report_error(&e.to_string(), a.json, core_exit_code(&e, true)),
    }
}

/// `Core::receive_address` has a frozen signature with no error channel: a
/// violated precondition (no open wallet, or an imported-key wallet still
/// locked) fails loudly with a typed message (B4-1's design). The CLI
/// translates that into the documented exit 3 (store error) with the typed,
/// user-safe message — never secret material.
fn call_receive(
    guard: &CoreGuard,
    network: Network,
    label: Option<String>,
    had_password: bool,
) -> Result<String, String> {
    // P5-FX-019a: the explicit "hand me an address" action allocates a
    // FRESH address via `new_receive_address` — unlike the frozen v0
    // `receive_address` (no error channel, it panicked on a broken
    // precondition) it returns a typed `CoreError` on every failure path,
    // including the 20-unused brake (`TooManyUnused`), so the CLI stays
    // panic-free without `catch_unwind`.
    let addr = match guard.run(|c, rt| rt.block_on(c.new_receive_address())) {
        Ok(Ok(a)) => a,
        Ok(Err(e)) => return Err(receive_failure_message(&e.to_string(), had_password)),
        Err(e) => return Err(receive_failure_message(&e.to_string(), had_password)),
    };
    // A `--label` still names the fresh address in the address book
    // (P3-B4-4): written after allocation; a label failure is reported,
    // not swallowed. P6-BOOK-1: the fresh address is our own (kind `own`),
    // so no contact-overwrite guard can fire — `replace` is moot here.
    if let Some(l) = label.filter(|l| !l.is_empty()) {
        match guard.run(|c, rt| rt.block_on(c.set_label(addr.clone(), Some(l.clone()), true))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => {
                return Err(receive_failure_message(&e.to_string(), had_password));
            }
        }
    }
    // Public display via the re-exported boundary types (PLAN §4.3).
    let params = Params::for_chain(network.chain());
    Ok(addr.display(&params))
}

/// A "no address source" failure on a locked imported-key wallet gets a
/// pointer at the fix (the typed message itself stays the API's).
fn receive_failure_message(msg: &str, had_password: bool) -> String {
    if !had_password && msg.contains("no address source") {
        format!("{msg} (pass --password-file or --password to unlock the keychain)")
    } else {
        msg.to_string()
    }
}

/// The one `address`/`receive` flow (card P3-B4-4: `receive` is the v1
/// name; `address` keeps working): pre-check the wallet, start the core,
/// unlock if a password was given (wrong password -> exit 2), then derive
/// the next unused external address. The password arrives already resolved
/// (P6-W2: `--password-file` / stdin / inline / `$RL_VAULT_PASSWORD`).
fn run_receive(
    cli: &Cli,
    label: &Option<String>,
    password: Option<SecretString>,
    code: Option<&str>,
    json: bool,
) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, json, EXIT_USAGE),
    };
    match wallet_state(&data_dir, cli.network.chain_name()) {
        WalletState::None => {
            return report_error(
                "no wallet in this data directory: run `create` or `restore` first",
                json,
                EXIT_STORE,
            );
        }
        WalletState::Many => {
            return report_error(
                "multiple wallet files found (v0: one wallet per data dir)",
                json,
                EXIT_STORE,
            );
        }
        WalletState::One => {}
    }
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, json, EXIT_STORE),
    };
    // Unlock if a password was given (wrong password -> exit 2). For HD
    // wallets the receive works while locked too (public derivation); the
    // unlock is what makes imported-key wallets derivable. P6-W2: the
    // resolved `SecretString` is consumed by the unlock. P6-V18: with
    // two-step unlock on, the unlock takes a code too.
    let had_password = password.is_some();
    if let Some(pw) = password
        && let Err(code) = unlock_wallet(&guard, pw, code, json)
    {
        return code;
    }
    match call_receive(&guard, cli.network, label.clone(), had_password) {
        Ok(addr) => {
            if json {
                print_json_line(&json!({ "ok": true, "address": addr }));
            } else {
                println!("{addr}");
            }
            // P6-V18 (lock-2fa spec §3): a locked receive derives from the
            // stored account key, which only an unlock checks against the
            // vault (047). Always on stderr, so `--json` stays one object
            // and a script that captures the address gets it alone.
            if !had_password {
                eprintln!("note: {LOCKED_RECEIVE_NOTE}");
            }
            EXIT_OK
        }
        Err(m) => report_error(&m, json, EXIT_STORE),
    }
}

fn cmd_address(cli: &Cli, a: &AddressArgs) -> i32 {
    let password = match vault_password_opt(a.password.as_deref(), a.password_file.as_deref()) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    run_receive(cli, &a.label, password, a.code.as_deref(), a.json)
}

/// `receive` (card P3-B4-4): the v1 name for the next unused receive
/// address — same flow and output as `address`.
fn cmd_receive(cli: &Cli, a: &ReceiveArgs) -> i32 {
    let password = match vault_password_opt(a.password.as_deref(), a.password_file.as_deref()) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    run_receive(cli, &a.label, password, a.code.as_deref(), a.json)
}

// ---------------------------------------------------------------------------
// v1 live-chain commands (card P3-B4-4)
//
// All run against a started `Core`, reading only the frozen
// `rl-core::api` surface (PLAN §4.3): `snapshot` (balances, sync, tip,
// peers), `history`, `receive_address` and the spend path
// (`draft_send` -> `confirm`). Strict `--json` stays one object on
// stdout; human progress goes to stdout as plain lines.

/// P6-V18 (lock-2fa spec §3): what a locked `receive` prints beside the
/// address.
const LOCKED_RECEIVE_NOTE: &str = "this address is not checked against the wallet's keys until you unlock \
     (pass --password-file to check it)";

/// P6-V18: the refusal when two-step unlock is on and no code came in.
const CODE_NEEDED: &str = "this wallet has Two-Factor Authentication (2FA) on: pass the code \
     from your authenticator app with --code or $RL_2FA_CODE, or run the command in a \
     terminal to be asked";

/// P6-V18 (findings 011 + 066, the CLI part): unlock for a command that
/// spends or derives. Core's `LockStatus` hint says whether two-step
/// unlock (2FA) is on; then the code comes from `--code`, then
/// `$RL_2FA_CODE`, then a prompt when stdin is a terminal — with no
/// terminal and no code the command stops with [`CODE_NEEDED`], never
/// waiting on input. If the hint is off but Core answers
/// `SecondFactorRequired` (the vault is what counts), the code is fetched
/// the same way and the unlock runs once more. The code goes only to
/// [`Core::unlock_with_code`]: it is never printed, logged or put in
/// `--json`.
///
/// D1 (`UNLOCK_OPENS_WINDOW = true`): this unlock also opens the 5-minute
/// spending window, so the command's later `confirm(draft, password)`
/// passes on a 2FA wallet without a second code.
///
/// Errors are reported here (plain words, exit 2 for the vault answers);
/// the `Err` carries the exit code.
fn unlock_wallet(
    guard: &CoreGuard,
    password: SecretString,
    code_flag: Option<&str>,
    json: bool,
) -> Result<(), i32> {
    let fail = |e: CoreError| report_error(&unlock_error_message(&e), json, v1_exit_code(&e));
    let code_or_fail =
        || second_factor_code(code_flag).map_err(|m| report_error(&m, json, EXIT_VAULT));
    let hint = guard
        .run(|c, _rt| c.lock_status().second_factor)
        .unwrap_or(false);
    let code = if hint { Some(code_or_fail()?) } else { None };
    let unlock = |pw: SecretString, code: Option<SecretString>| {
        guard
            .run(|c, rt| rt.block_on(c.unlock_with_code(pw, code)))
            .flatten()
    };
    if hint {
        return unlock(password, code).map(drop).map_err(fail);
    }
    match unlock(password.clone(), None) {
        Ok(_) => Ok(()),
        Err(CoreError::SecondFactorRequired) => {
            let code = code_or_fail()?;
            unlock(password, Some(code)).map(drop).map_err(fail)
        }
        Err(e) => Err(fail(e)),
    }
}

/// P6-V18: the two-step unlock code — `--code`, then `$RL_2FA_CODE`, then
/// a prompt on a terminal (the answer is read like the `confirm send?`
/// line; the terminal shows what is typed, as it does for that line).
/// No terminal and no code is an error, never a wait.
fn second_factor_code(flag: Option<&str>) -> Result<SecretString, String> {
    use std::io::IsTerminal;
    if let Some(c) = flag.map(str::trim).filter(|c| !c.is_empty()) {
        return Ok(Zeroizing::new(c.to_string()));
    }
    if let Some(c) = env_nonempty("RL_2FA_CODE").map(Zeroizing::new) {
        let t = c.trim();
        if !t.is_empty() {
            return Ok(Zeroizing::new(t.to_string()));
        }
    }
    if !std::io::stdin().is_terminal() {
        return Err(CODE_NEEDED.into());
    }
    eprint!("2FA code: ");
    let _ = std::io::stderr().flush();
    let mut line = Zeroizing::new(String::new());
    match std::io::stdin().read_line(&mut line) {
        Ok(n) if n > 0 && !line.trim().is_empty() => Ok(Zeroizing::new(line.trim().to_string())),
        _ => Err("no 2FA code entered".into()),
    }
}

/// P6-V18: an unlock refusal in plain words. Core's own texts already say
/// what to do for a wrong code, a wait ("Wait 30 seconds, then enter a new
/// code.") and a changed wallet file; the CLI adds where a code comes from
/// and what the clock hint is about.
fn unlock_error_message(e: &CoreError) -> String {
    match e {
        CoreError::SecondFactorRequired => CODE_NEEDED.into(),
        CoreError::ClockOff => "That code is not right, and this computer's clock looks wrong: \
             check its date and time, then try a new code."
            .into(),
        _ => e.to_string(),
    }
}

/// P6-V18: a confirm refusal in plain words. `SpendingWindowClosed` here
/// means the 5-minute sending window that the unlock opened ran out while
/// the `confirm send?` prompt waited: nothing was signed or sent.
/// P6-X28 (the owner, 11-25, Q1 = A): `BroadcastRejected` means two network
/// peers refused the send and Core undid it.
fn confirm_error_message(e: &CoreError) -> String {
    match e {
        CoreError::SpendingWindowClosed => "the 5-minute sending window closed before the send \
             was confirmed, so nothing was sent: run the command again"
            .into(),
        CoreError::BroadcastRejected { reason: r, .. } => format!(
            "broadcast rejected: two network peers refused it ({r}). {}",
            rl_core::broadcast::NOTHING_RECORDED
        ),
        _ => e.to_string(),
    }
}

/// P6-X88c C2: a refused CONSOLIDATION confirm (a round-1 coin locked after
/// the plan) gets its own line: the Send sentence's "this send" is wrong
/// there. Send, asset sends, sweeps and futures keep Core's own sentence.
fn consolidate_confirm_error_message(e: &CoreError) -> String {
    match e {
        CoreError::CollateralLocked { .. } => {
            "A coin in this plan is a locked smartnode collateral. Nothing was sent.".into()
        }
        _ => confirm_error_message(e),
    }
}

/// v1 (runtime-backed) error -> exit code: vault failures stay 2, every
/// other `CoreError` (no wallet, funds, broadcast, I/O, ...) is a store
/// error (3).
fn v1_exit_code(e: &CoreError) -> i32 {
    match e {
        CoreError::WrongPassword | CoreError::WalletLocked => EXIT_VAULT,
        // P6-V18: the two-step unlock (2FA) and sending-window refusals
        // are vault answers too; `WalletFileChanged` stays a store error.
        CoreError::SecondFactorRequired
        | CoreError::SecondFactorWrong
        | CoreError::SecondFactorWait { .. }
        | CoreError::ClockOff
        | CoreError::SpendingWindowClosed => EXIT_VAULT,
        _ => EXIT_STORE,
    }
}

/// `--timeout` value: a bare number is seconds; a trailing `s`/`m`/`h`
/// picks the unit (`30s`, `5m`, `1h`). clap has no Duration parser.
fn parse_timeout(s: &str) -> Result<Duration, String> {
    let (num, unit) = match s.as_bytes().last() {
        Some(b'0'..=b'9') => (s, 's'),
        Some(unit @ b'a'..=b'z') => (&s[..s.len() - 1], *unit as char),
        _ => return Err(format!("invalid duration {s:?}")),
    };
    let n: u64 = num
        .parse()
        .map_err(|e| format!("invalid duration {s:?}: {e}"))?;
    Ok(match unit {
        's' => Duration::from_secs(n),
        'm' => Duration::from_secs(n * 60),
        'h' => Duration::from_secs(n * 3600),
        other => return Err(format!("invalid duration unit {other:?} (use s/m/h)")),
    })
}

/// Satoshis -> RTM (always 8 decimals: the CLI's columns line up) for human
/// output.
fn rtm(sats: u64) -> String {
    rl_core::amount::format_fixed(sats, rl_core::amount::DECIMALS)
}

/// Sync phase -> stable snake-case name (JSON and human).
fn phase_name(p: SyncPhase) -> &'static str {
    match p {
        SyncPhase::Idle => "idle",
        SyncPhase::Headers => "headers",
        SyncPhase::Scanning => "scanning",
        SyncPhase::SteadyState => "steady_state",
    }
}

/// Core's finality depth (the "6" in "Unconfirmed n/6"). Named once here so the
/// history wording and its test share it (P6-BADGE-2 item 4 — the same words the
/// GUI reads).
const FINAL_DEPTH: u64 = rl_core::api::FINALITY_DEPTH;

/// Tx status + confirmations + the InstantSend fact -> the user's status
/// word (§6.3 / P6-BADGE-2 item 4): Unverified / Conflicted / Dropped keep
/// their words; a ChainLock (Final), six-block depth, or an InstantSend-locked
/// payment once in a block reads "confirmed"; otherwise "unconfirmed n/6"
/// (0 when not yet in a block — a locked-but-unmined payment reads it too,
/// with the lock carried by the "(instantsend)" note / the JSON's
/// `instant_locked`). With no usable tip (`None`, or a stale tip below the
/// height) the count can't be computed -> the bare "unconfirmed" word.
/// Mirrors `rl_gui::vm::format::status_badge` exactly (item 4: the same
/// words the GUI reads).
fn status_word(s: TxStatus, height: Option<u32>, tip: Option<u32>, instant_locked: bool) -> String {
    match s {
        TxStatus::Unverified => return "unverified".to_string(),
        TxStatus::Conflicted => return "conflicted".to_string(),
        TxStatus::Dropped => return "dropped".to_string(),
        _ => {}
    }
    // An InstantSend-locked payment: the ledger's `instant_locked` fact, or
    // the ledger's `Instant` state (IS-locked while unmined) — the two agree,
    // so either signals the lock (the GUI maps them identically).
    let locked = instant_locked || s == TxStatus::Instant;
    let confs: Option<u64> = match (height, tip) {
        (Some(h), Some(t)) if t >= h => Some(u64::from(t - h + 1)),
        (None, _) => Some(0), // not in a block
        _ => None,            // mined but no usable tip
    };
    let in_block = height.is_some();
    let confirmed =
        s == TxStatus::Final || confs.is_some_and(|c| c >= FINAL_DEPTH) || (locked && in_block);
    if confirmed {
        return "confirmed".to_string();
    }
    match (in_block, confs) {
        (false, _) => "unconfirmed 0/6".to_string(),
        (true, Some(c)) => format!("unconfirmed {c}/{FINAL_DEPTH}"),
        (true, None) => "unconfirmed".to_string(),
    }
}

/// `sync`: run until the runtime reports steady state, printing progress
/// as it goes (one line per change of phase/height/target/peers).
/// `--timeout` caps the wait — the test hook: a temp data dir with no
/// network is stopped by the flag, not by a peer. Exit 5 when the timeout
/// lands first; exit 0 once steady state is reached. Strict `--json`
/// prints nothing until the end, then one object.
///
/// The real startup (PLAN §5.2) runs on the driver's plain `std::thread`
/// (`LiveDriver::spawn_startup`, P5-A0-2), never inside this process's
/// tokio runtime: the production side (`LiveNet`) calls `block_on` on a
/// runtime of its own, which panics from within a runtime context
/// (P3-B4-9 item 3). A failed phase retries every 5 s until `--timeout`;
/// the snapshot poll below decides the exit — steady state first, then
/// the timeout — and the thread is stopped (and joined) by the guard's
/// drop through `LiveDriver::stop`, before `Core::shutdown` clears the
/// slot.
fn cmd_sync(cli: &Cli, a: &SyncArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    // P4F-5 decision 1: `--electrum` turns the verified-Electrum asset
    // resolver on with the curated servers (or the `--electrum-server`
    // overrides); `--socks5` rides along the same way `restore --fast`
    // routes its connections.
    let electrum_servers: Vec<String> = if a.electrum_server.is_empty() {
        CURATED_ELECTRUM_SERVERS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        a.electrum_server.clone()
    };
    let electrum_on = a.electrum || !a.electrum_server.is_empty();
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        true, // only `sync` drives the live side (P3-B4-9 item 2)
        electrum_on.then_some(electrum_servers.as_slice()),
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // P4-A1-3 (decision 4): the startup-to-steady driver is shared
    // with `restore --fast` (`drive_to_steady`); `--timeout` caps
    // the wait exactly as before.
    // P4-A4-1: `--follow` keeps the core alive after steady state —
    // the steady-state pump runs every 5 s until Ctrl-C or
    // `--follow-secs`, printing a line per new tip. The terminal
    // "synced"/JSON print defers to the follow phase (log_done=false)
    // so strict `--json` stays one object at the very end.
    if a.follow {
        let c = drive_to_steady(&guard, a.json, a.timeout, false);
        if c == EXIT_OK {
            drive_follow(&guard, a.json, a.follow_secs)
        } else {
            c
        }
    } else {
        drive_to_steady(&guard, a.json, a.timeout, true)
    }
}

/// Drive the started core to steady state, printing progress as it goes
/// (one line per change of phase/height/target/peers). Shared by `sync`
/// and `restore --fast` (P4-A1-3 decision 4): both wire the live side and
/// both need the same startup-to-steady driver.
///
/// The real startup (PLAN §5.2) runs on the driver's plain
/// `std::thread` (P5-A0-2: `LiveDriver::spawn_startup`), never inside
/// this process's tokio runtime: the production side (`LiveNet`) calls
/// `block_on` on a runtime of its own, which panics from within a runtime
/// context (P3-B4-9 item 3). A failed phase retries every 5 s (the
/// driver's warning goes through `tracing`, so strict `--json` stdout
/// stays one object); the snapshot poll below decides the exit — steady
/// state first, then the timeout. The thread is stopped (and joined) by
/// the guard's drop through `LiveDriver::stop` before `Core::shutdown`
/// clears the slot. `timeout` `None` (the `restore --fast` case) waits
/// indefinitely. Exit 5 when the timeout lands first; exit 0 once steady
/// state is reached. Strict `--json` prints nothing until the end, then
/// one object.
///
/// `log_done`: print the terminal "synced"/JSON object. `sync --follow`
/// (P4-A4-1) passes `false`: the follow phase keeps running and prints
/// the final object, so strict `--json` stays one object at the very
/// end.
fn drive_to_steady(
    guard: &CoreGuard,
    json: bool,
    timeout: Option<Duration>,
    log_done: bool,
) -> i32 {
    let started = Instant::now();
    // P4-B1-F10 decision 3: the one deadline — `--timeout` bounds the
    // whole sync, including the steady-round catch-up (the driver's
    // steady round takes the time left). No timeout (also `restore
    // --fast`) → no deadline: the catch-up fetches as before.
    let deadline = timeout.map(|t| started + t);
    // P6-F014b: the dedupe key for the sync line — it rides the running
    // step ("reading 2,638 blocks for futures and assets") so a step change
    // repaints even when the numbers don't move.
    type SyncLine = (SyncPhase, u32, u32, u32, Option<u64>, Option<String>);
    let mut last: Option<SyncLine> = None;

    // The driver owns the startup thread: attempt `spv_startup` now,
    // retry a failed phase every 5 s, stop on the flag (its stop flag —
    // the guard's drop stops and joins the thread before shutdown).
    // `sync` always has a driver: the sideless path of `start_core`
    // returns an error for a live command instead.
    let Some(driver) = guard.driver() else {
        return report_error(
            "live driver unavailable (the live side must be wired for sync)",
            json,
            EXIT_STORE,
        );
    };
    // Fable 028a (P5-FX-028a): watch the bus before the startup begins —
    // `tip_agreed` is the last `Tip` event's `agreed` (null until a `Tip`
    // arrives): the startup pass and every steady round carry their
    // agreement on the event itself (P5-FX-028a-F1), and no `Tip` can be
    // part of the snapshot.
    let mut events = match guard.run(|c, _rt| c.subscribe()) {
        Ok(rx) => rx,
        Err(e) => return report_error(&e.to_string(), json, v1_exit_code(&e)),
    };
    let mut tip_agreed: Option<bool> = None;
    // P6-X123: a round of this run ended the sync.
    let mut round_ran = false;
    driver.spawn_startup();

    let code = loop {
        // Fable 028a (P5-FX-028a-F1): drain the bus each pass —
        // `tip_agreed` is the last `Tip`'s agreement (null until a `Tip`
        // arrives; the warning stays for the operator, the flag now rides
        // the event).
        while let Ok(ev) = events.try_recv() {
            if let rl_core::api::Event::Tip { agreed, .. } = &ev {
                tip_agreed = Some(*agreed);
            }
            // P6-V31: a refused Electrum server says so; the run has
            // already moved on (next server or the P2P scan).
            if let Some(line) = cert_refusal_line(&ev) {
                eprintln!("{line}");
            }
        }
        let snap = match guard.run(|c, _rt| c.snapshot()) {
            Ok(s) => s,
            Err(e) => break report_error(&e.to_string(), json, v1_exit_code(&e)),
        };
        // Fable 016 (D3): nothing reports synced while a scan start
        // sits below the header store's base — `uncovered_below` is
        // set (the store is being extended down; the driver retries).
        // A SteadyState phase left over from an earlier startup is NOT
        // synced in that window.
        let incomplete = snap.sync.uncovered_below;
        let synced = snap.sync.phase == SyncPhase::SteadyState && incomplete.is_none();
        if !json {
            // P6-F014b: the honest step — while a hidden-catch-up or
            // withheld-resolution fetch runs, the runtime's step slot
            // says what is happening ("reading 2,638 blocks for futures and
            // assets") instead of the line reading a finished "scanning N/N eta
            // 0s". It rides the dedupe key, so the line updates as the
            // step appears and clears.
            let step = rl_core::spv::spv_sync_step();
            let key = (
                snap.sync.phase,
                snap.sync.height,
                snap.sync.target_height,
                snap.sync.peers,
                incomplete,
                step.clone(),
            );
            if last.is_none() || Some(key.clone()) != last {
                let eta = snap
                    .sync
                    .eta_secs
                    .map(|s| format!(" eta {s}s"))
                    .unwrap_or_default();
                let step_suffix = step.as_deref().map_or(String::new(), |s| format!(" — {s}"));
                println!(
                    "sync: {} {}/{} peers {}{}{}",
                    phase_name(snap.sync.phase),
                    snap.sync.height,
                    snap.sync.target_height,
                    snap.sync.peers,
                    eta,
                    step_suffix
                );
                // Fable 016 (D3): the incomplete line — one line, same
                // wording as the GUI's sync pill.
                if let Some(base) = incomplete {
                    println!("incomplete: history below {base} not scanned yet");
                }
                last = Some(key);
            }
        }
        if synced {
            // P4-B1-F5E decision 1: steady state means the startup
            // thread returned and the runtime is back in the slot — run
            // the round once after startup (and on every steady-state
            // round): pump → tip time → hidden-tx catch-up → tick.
            // Best-effort; warnings only (the driver's).
            if !round_ran {
                driver.steady_round(deadline);
            }
            // P6-AS7: what the round's full blocks showed can owe a check of
            // the blocks above (a restore): the next round runs it.
            if rl_core::spv::spv_scan_state() == Some(rl_core::spv::ScanState::Recheck) {
                driver.steady_round(deadline);
            }
            // P4F-5 decision 1/3: the sync-side resolver ran with the
            // phases (and the steady round just now) — count what it
            // verified this process (0 with Electrum off / no held
            // assets); a per-asset failure is a warning, never an exit.
            let assets_resolved = rl_core::spv::spv_assets_resolved().unwrap_or(0);
            if log_done {
                if json {
                    print_json_line(&sync_json(
                        true,
                        &snap,
                        assets_resolved,
                        take_last_warn().as_deref(),
                        tip_agreed,
                    ));
                } else {
                    println!("synced: steady state at height {}", snap.tip_height);
                    if assets_resolved > 0 {
                        println!("resolved {assets_resolved} asset(s)");
                    }
                }
            }
            break EXIT_OK;
        }
        // P6-X123: a startup that ends with blocks still to read in full (or
        // a re-check owed) says `Scanning`; the rounds are what finishes it.
        if rl_core::spv::spv_startup_done() {
            driver.steady_round(deadline);
            round_ran = true;
        }
        match timeout {
            Some(t) if started.elapsed() >= t => {
                let assets_resolved = rl_core::spv::spv_assets_resolved().unwrap_or(0);
                if json {
                    print_json_line(&sync_json(
                        false,
                        &snap,
                        assets_resolved,
                        take_last_warn().as_deref(),
                        tip_agreed,
                    ));
                } else {
                    println!(
                        "not synced after {:?}: {} {}/{}",
                        t,
                        phase_name(snap.sync.phase),
                        snap.sync.height,
                        snap.sync.target_height
                    );
                }
                break EXIT_NOT_SYNCED;
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(500));
    };

    // The guard's drop stops the driver (both threads' stop flag,
    // bounded joins) before `Core::shutdown` clears the slot: a startup
    // retry in flight must not race it (P3-B4-9 item 3).
    code
}

/// `sync --follow` (P4-A4-1 decision 3): after steady state, run the
/// steady-state round every 5 s until `follow_secs` elapses. Each round
/// re-syncs headers when a peer announced a new tip (or every 30 s),
/// scans from `scanned_height + 1` to the new tip, and runs one mempool
/// step (the `LiveSide::pump` steps); the runtime applies the events as
/// the startup phases do. A line is printed per new tip; the terminal
/// object (one line / one JSON object) prints at the end — strict
/// `--json` prints nothing before it.
///
/// The round runs inline on THIS thread (`driver.steady_round`: pump →
/// tip time → catch-up → tick; the catch-up `block_on`s on the driver's
/// own small runtime): `LiveSide::pump` calls `block_on` on the side's
/// own tokio runtime, which panics from inside a runtime context
/// (P3-B4-9 item 3) — the same reason `sync` runs the startup on the
/// driver's plain thread.
///
/// Ctrl-C note (P4-A4-1): the allowlist is closed (no `ctrlc`/`signal-hook`)
/// and the repo bans raw-FFI code outside `rl-ghostrider/src/ffi.rs`
/// (AGENTS.md rule 4), so stable Rust 1.95 has no in-process SIGINT hook —
/// a bare Ctrl-C keeps the platform default (terminates the process).
/// `--follow-secs` is the graceful, tested stop (the regtest E2E drives a
/// bounded follow); an operator who wants a longer window just passes a
/// bigger number.
fn drive_follow(guard: &CoreGuard, json: bool, follow_secs: Option<u64>) -> i32 {
    let started = Instant::now();
    let Some(driver) = guard.driver() else {
        return report_error(
            "live driver unavailable (the live side must be wired for sync)",
            json,
            EXIT_STORE,
        );
    };
    let mut last_tip: Option<u32> = guard.run(|c, _rt| c.snapshot()).ok().map(|s| s.tip_height);
    // P4F-5: the steady rounds re-run the resolver (the pump); report
    // newly verified assets as they arrive, cumulatively.
    let mut last_resolved = 0u32;
    // Fable 028a (P5-FX-028a-F1): tip agreement is tracked on the bus
    // across the follow rounds, exactly as in `drive_to_steady` —
    // `tip_agreed` is the last `Tip`'s agreement (null until a `Tip`
    // arrives); the terminal object reports the state when the window
    // closes.
    let mut events = match guard.run(|c, _rt| c.subscribe()) {
        Ok(rx) => rx,
        Err(_) => return report_error("event bus unavailable", json, EXIT_STORE),
    };
    let mut tip_agreed: Option<bool> = None;
    if !json {
        println!(
            "following: steady state at height {} — one pump every 5 s{} (Ctrl-C exits; --follow-secs stops cleanly)",
            last_tip.unwrap_or_default(),
            match follow_secs {
                Some(s) => format!(" until {s} s"),
                None => String::from(" (no --follow-secs: runs until Ctrl-C)"),
            }
        );
    }
    'follow: loop {
        // 5 s in 250 ms slices so the stop check is prompt (and a future
        // in-process signal flag can land between slices for free).
        for _ in 0..20 {
            if follow_secs.is_some_and(|s| started.elapsed() >= Duration::from_secs(s)) {
                break 'follow;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        // The same round as `sync`'s steady state (P4-B1-F5E/F7): pump,
        // the tip's verified time, the hidden-tx catch-up, then tick, so a
        // future mined or unlocked while following is seen too.
        // P4-B1-F10: `None` — the sync's deadline has already passed here;
        // follow rounds keep catching up unbounded, as before this card.
        driver.steady_round(None);
        // Fable 028a (P5-FX-028a-F1): drain the bus after each round —
        // the pump's `Tip` carries the round's agreement, so an unagreed
        // round now reports `tip_agreed: false` for that round.
        while let Ok(ev) = events.try_recv() {
            if let rl_core::api::Event::Tip { agreed, .. } = &ev {
                tip_agreed = Some(*agreed);
            }
            // P6-V31: a refused Electrum server says so; the run has
            // already moved on (next server or the P2P scan).
            if let Some(line) = cert_refusal_line(&ev) {
                eprintln!("{line}");
            }
        }
        // P4F-5 decision 3: the steady round re-ran the resolver — report
        // newly verified assets as they arrive (cumulative; a per-asset
        // failure is a warning there, never an exit).
        let resolved = rl_core::spv::spv_assets_resolved().unwrap_or(0);
        if resolved > last_resolved {
            last_resolved = resolved;
            if !json {
                println!("resolved {resolved} asset(s)");
            }
        }
        match guard.run(|c, _rt| c.snapshot()) {
            Ok(s) => {
                if Some(s.tip_height) != last_tip {
                    if !json {
                        println!(
                            "follow: tip height {} (chainlock {})",
                            s.tip_height, s.tip_chainlocked
                        );
                    }
                    last_tip = Some(s.tip_height);
                }
            }
            Err(e) => eprintln!("sync --follow: snapshot: {e} (retrying)"),
        }
    }
    // Fable 028a (P5-FX-028a-F1): a last drain so the terminal object
    // reflects the final round's agreement.
    while let Ok(ev) = events.try_recv() {
        if let rl_core::api::Event::Tip { agreed, .. } = &ev {
            tip_agreed = Some(*agreed);
        }
        // P6-V31: a refused Electrum server says so; the run has
        // already moved on (next server or the P2P scan).
        if let Some(line) = cert_refusal_line(&ev) {
            eprintln!("{line}");
        }
    }
    let snap = guard.run(|c, _rt| c.snapshot()).ok();
    let resolved = rl_core::spv::spv_assets_resolved().unwrap_or(0);
    match &snap {
        Some(s) => {
            if json {
                print_json_line(&sync_json(
                    s.sync.phase == SyncPhase::SteadyState,
                    s,
                    resolved,
                    take_last_warn().as_deref(),
                    tip_agreed,
                ));
            } else {
                println!(
                    "follow: stopped at height {} ({})",
                    s.tip_height,
                    match follow_secs {
                        Some(s) => format!("{s} s elapsed"),
                        None => "interrupted".to_string(),
                    }
                );
                if resolved > 0 {
                    println!("resolved {resolved} asset(s)");
                }
            }
        }
        None => {
            if !json {
                println!("follow: stopped (snapshot unavailable)");
            }
        }
    }
    EXIT_OK
}

/// The one `sync` object (success and timeout paths).
///
/// Fable 028a (P5-FX-028a): every exit — including exit 5 (not synced
/// yet) — also carries `phase_error` (the last phase error this process
/// saw, or null), `scanned_height` (the scan height: how far the ledger
/// scan reached) and `tip_agreed` (the last `Tip` event's agreement —
/// null until a `Tip` arrives; an unagreed tip pauses Final by depth,
/// P5-FX-028a-F1). `phase` is
/// the last phase reached and `tip_height`/`tip_hash` the header tip —
/// those existed before this card and keep their names and meanings.
fn sync_json(
    synced: bool,
    snap: &Snapshot,
    assets_resolved: u32,
    phase_error: Option<&str>,
    tip_agreed: Option<bool>,
) -> Value {
    json!({
        "ok": true,
        "synced": synced,
        "phase": phase_name(snap.sync.phase),
        "height": snap.sync.height,
        "target_height": snap.sync.target_height,
        "peers": snap.sync.peers,
        "eta_secs": snap.sync.eta_secs,
        // Fable 016 (D3): set while a scan start sits below the header
        // store's base — nothing is synced while it is (see the
        // "incomplete" line in drive_to_steady).
        "uncovered_below": snap.sync.uncovered_below,
        "tip_height": snap.tip_height,
        "tip_hash": snap.tip_hash.to_string(),
        "tip_chainlocked": snap.tip_chainlocked,
        // P4F-5 decision 3: asset ids that reached a `Verified` metadata
        // row through the sync-side resolver during this process's life
        // (0 with Electrum off or no held assets).
        "assets_resolved": assets_resolved,
        "scanned_height": snap.sync.height,
        "tip_agreed": tip_agreed,
        "phase_error": phase_error,
    })
}

/// `balance`: the cached RTM balances (§6.3: confirmed / unconfirmed /
/// future-locked, plus P6-X36's maturing rewards: coinbase coins under 101
/// confirmations). No wallet means all-zero balances — the API has no
/// error channel for this read.
fn cmd_balance(cli: &Cli, a: &BalanceArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    let snap = w.snapshot();
    let b = snap.balances;
    if a.json {
        print_json_line(&balance_json(&b));
    } else {
        println!("{}", balance_text(&b));
    }
    EXIT_OK
}

/// The `balance --json` object: each amount in satoshi and as an RTM string.
fn balance_json(b: &rl_core::api::Balances) -> serde_json::Value {
    json!({
        "ok": true,
        "confirmed_sats": b.confirmed_sats,
        "unconfirmed_sats": b.unconfirmed_sats,
        "future_locked_sats": b.future_locked_sats,
        "maturing_sats": b.maturing_sats,
        "confirmed_rtm": rtm(b.confirmed_sats),
        "unconfirmed_rtm": rtm(b.unconfirmed_sats),
        "future_locked_rtm": rtm(b.future_locked_sats),
        "maturing_rtm": rtm(b.maturing_sats),
    })
}

/// The `balance` text: one line per amount, no trailing newline.
fn balance_text(b: &rl_core::api::Balances) -> String {
    format!(
        "confirmed:     {} sat ({})\n\
         unconfirmed:   {} sat ({})\n\
         future locked: {} sat ({})\n\
         maturing:      {} sat ({}; rewards spendable at 101 confirmations)",
        b.confirmed_sats,
        rtm(b.confirmed_sats),
        b.unconfirmed_sats,
        rtm(b.unconfirmed_sats),
        b.future_locked_sats,
        rtm(b.future_locked_sats),
        b.maturing_sats,
        rtm(b.maturing_sats)
    )
}

/// Parse a human units string (`1.5`, `3`, `0.00000001`) into base units
/// on the RTM scale (value × 10^8, like [`asset_amount`] reads back).
/// Up to 8 decimal places; an amount with more decimals than the asset
/// declares is refused by the wallet's `validateAmount` gate (P4-B3-2).
///
/// P6-V30: the reading is `rl_core::amount`'s, the one every GUI amount box
/// uses (".5" is half a unit); only the wording is the CLI's.
fn parse_asset_amount(s: &str) -> Result<i64, String> {
    use rl_core::amount::{AmountError, DECIMALS, parse_i64};
    let s = s.trim();
    parse_i64(s, DECIMALS).map_err(|e| match e {
        AmountError::Empty => "amount is empty".to_owned(),
        AmountError::NotANumber => format!("'{s}' is not a plain decimal number"),
        AmountError::TooManyDecimals(_) => format!("'{s}' has more than 8 decimal places"),
        AmountError::TooLarge => format!("'{s}' is too large"),
    })
}

/// The asset amount in the asset's decimals: `base / 10^(8−decimals)` as a
/// fixed-point string (Core stores RTM-scale base units for everything).
fn asset_amount(base: i64, decimals: Option<u8>) -> String {
    let Some(d) = decimals else {
        // Unknown decimals (metadata not yet resolved): raw base integer.
        return base.to_string();
    };
    let sign = if base < 0 { "-" } else { "" };
    // value = base / 1e8 (Core's RTM-scale unit); exactly `decimals` digits
    // follow (cut, not rounded).
    format!(
        "{sign}{}",
        rl_core::amount::format_fixed(base.unsigned_abs(), d)
    )
}

/// The flat `[start, end, …]` unique-range pairs (end exclusive) in human
/// form: each range as an inclusive `start-last`; a single id is just the id.
fn format_ranges(flat: &[u64]) -> String {
    let mut parts = Vec::with_capacity(flat.len() / 2);
    for chunk in flat.chunks_exact(2) {
        let (s, e) = (chunk[0], chunk[1]);
        if e > s {
            let last = e - 1;
            parts.push(if last == s {
                s.to_string()
            } else {
                format!("{s}-{last}")
            });
        }
    }
    parts.join(", ")
}

/// One asset row as a JSON object (spec 06). `name`/`decimals` are `null`
/// until metadata is resolved (P4-A3); `amount` is the formatted string and
/// `amount_base` the raw base units.
fn asset_json(ab: &AssetBalance) -> Value {
    json!({
        "id": ab.asset_id,
        "name": ab.meta.as_ref().map(|m| m.name.as_str()),
        "decimals": ab.meta.as_ref().map(|m| m.decimals),
        "unique": ab.meta.as_ref().map(|m| m.unique).unwrap_or(false),
        "amount": asset_amount(ab.balance, ab.meta.as_ref().map(|m| m.decimals)),
        "amount_base": ab.balance,
        "unique_ids": ab.unique_ids,
    })
}

/// `assets`: per-asset holdings (spec 06) through `Core::assets`. One row
/// per held asset — the id, name/decimals when metadata is resolved (else
/// "unknown"), the amount in the asset's decimals, and the merged unique-id
/// ranges. No wallet means an empty list — the API has no error channel for
/// this read.
fn cmd_assets(cli: &Cli, a: &AssetsArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    let assets = match w.assets() {
        Ok(list) => list,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if assets.is_empty() {
        if a.json {
            print_json_line(&json!({ "ok": true, "assets": [] }));
        } else {
            println!("no assets");
        }
        return EXIT_OK;
    }
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "assets": assets.iter().map(asset_json).collect::<Vec<_>>(),
        }));
    } else {
        for ab in &assets {
            let name = ab
                .meta
                .as_ref()
                .map(|m| m.name.as_str())
                .unwrap_or("unknown");
            let decimals = match ab.meta.as_ref().map(|m| m.decimals) {
                Some(d) => d.to_string(),
                None => "unknown".to_string(),
            };
            let amount = asset_amount(ab.balance, ab.meta.as_ref().map(|m| m.decimals));
            println!("{}", ab.asset_id);
            println!("  name:     {name}");
            println!("  decimals: {decimals}");
            println!("  amount:   {amount}");
            if !ab.unique_ids.is_empty() {
                println!("  ranges:   {}", format_ranges(&ab.unique_ids));
            }
        }
    }
    EXIT_OK
}

/// `history`: the ledger's tx rows through `Core::history` (no wallet ->
/// empty list, per the frozen API). Human mode: one row per line; strict
/// JSON: one object with a `transactions` array.
fn cmd_history(cli: &Cli, a: &HistoryArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    // The current tip — the wallet's persisted chain tip: the reference
    // for "unconfirmed n/6".
    let tip: Option<u32> = Some(w.snapshot().tip_height);
    let rows = match w.history(&HistoryQuery {
        from: a.from,
        to: a.to,
        label: a.label.clone(),
        asset_id: a.asset.clone(),
        direction: None,
        futures_only: false,
        futures_history: false,
        kinds: Default::default(),
        before: None,
        limit: a.limit,
    }) {
        Ok(r) => r,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if rows.is_empty() {
        if a.json {
            print_json_line(&json!({ "ok": true, "transactions": [] }));
        } else {
            println!("no transactions");
        }
        return EXIT_OK;
    }
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "transactions": rows.iter().map(|t| tx_json(t, tip)).collect::<Vec<_>>(),
        }));
    } else {
        for t in &rows {
            let h = t
                .height
                .map(|h| format!("h{h}"))
                .unwrap_or_else(|| "unmined".to_string());
            let label = t
                .label
                .as_deref()
                .map(|l| format!("  [{l}]"))
                .unwrap_or_default();
            // P6-BADGE-2 item 4: the same words as the GUI; an InstantSend-locked
            // payment (the ledger's `instant_locked` fact, or the `Instant`
            // state) also carries the "instantsend" note.
            let locked = t.instant_locked || t.status == TxStatus::Instant;
            let inst = if locked { "  (instantsend)" } else { "" };
            println!(
                "{}  {}  {}  {}  {:+} sat{}{}",
                t.txid,
                h,
                t.timestamp,
                status_word(t.status, t.height, tip, locked),
                t.net_sats,
                label,
                inst
            );
        }
    }
    EXIT_OK
}

/// One history row as a JSON object. `tip` drives the "n/6" count in the status
/// word; `instant_locked` is surfaced (P6-BADGE-2 item 4 — the lock the GUI
/// shows as the icon).
fn tx_json(t: &TxSummary, tip: Option<u32>) -> Value {
    json!({
        "txid": t.txid.to_string(),
        "height": t.height,
        "timestamp": t.timestamp,
        "status": status_word(t.status, t.height, tip, t.instant_locked),
        "instant_locked": t.instant_locked,
        "net_sats": t.net_sats,
        "label": t.label,
    })
}

/// `status`: tip, chainlock state, sync progress and the live finality
/// modes, straight from the cached snapshot (no I/O).
///
/// Live-mode semantics (§5.7): `chainlock` is the snapshot's
/// `tip_chainlocked` — a verified ChainLock pinning the tip (mainnet has
/// produced none since height 1,122,354, so it reads `false` there). The
/// frozen API exposes no InstantSend live-state field (IS locks surface
/// per tx as `TxStatus::Instant`), so `instant_send` is reported as
/// `null`/n-a rather than guessed.
fn cmd_status(cli: &Cli, a: &StatusArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    let snap = w.snapshot();
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "tip": {
                "height": snap.tip_height,
                "hash": snap.tip_hash.to_string(),
                "chainlocked": snap.tip_chainlocked,
            },
            "sync": {
                "phase": phase_name(snap.sync.phase),
                "height": snap.sync.height,
                "target_height": snap.sync.target_height,
                "peers": snap.sync.peers,
                "eta_secs": snap.sync.eta_secs,
            },
            "live": {
                "chainlock": snap.tip_chainlocked,
                "instant_send": Value::Null,
            },
        }));
    } else {
        println!("tip:         {} ({})", snap.tip_height, snap.tip_hash);
        println!(
            "chainlocked: {}",
            if snap.tip_chainlocked { "yes" } else { "no" }
        );
        println!(
            "sync:        {} {}/{} peers {}",
            phase_name(snap.sync.phase),
            snap.sync.height,
            snap.sync.target_height,
            snap.sync.peers
        );
        println!(
            "chainlock:   {}",
            if snap.tip_chainlocked {
                "live at tip"
            } else {
                "off"
            }
        );
        println!("instant send: n/a (core API does not report IS live state)");
    }
    EXIT_OK
}

/// `peers`: the cached peer summary (connected / limit / distinct /16
/// subnets — §5.3 diversity).
fn cmd_peers(cli: &Cli, a: &PeersArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    let snap = w.snapshot();
    let p = snap.peers;
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "connected": p.connected,
            "limit": p.limit,
            "distinct_subnets": p.distinct_subnets,
        }));
    } else {
        println!(
            "peers: {} of {} connected, {} distinct /16 subnets",
            p.connected, p.limit, p.distinct_subnets
        );
    }
    EXIT_OK
}

// ---------------------------------------------------------------------------
// outbound services (P4-B4-2, PLAN §6.10)

/// A parsed `services set` target (card decision 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceTarget {
    FiatPrice(bool),
    UpdateCheck(bool),
    IpfsPreviews(IpfsPreviews),
}

impl ServiceTarget {
    fn apply(&self, services: &mut ServicesSettings) {
        match self {
            Self::FiatPrice(v) => services.fiat_price = *v,
            Self::UpdateCheck(v) => services.update_check = *v,
            Self::IpfsPreviews(v) => services.ipfs_previews = *v,
        }
    }

    fn shown(&self) -> &'static str {
        match self {
            Self::FiatPrice(v) | Self::UpdateCheck(v) => {
                if *v {
                    "on"
                } else {
                    "off"
                }
            }
            Self::IpfsPreviews(v) => v.as_str(),
        }
    }
}

/// Parse `services set <name> <value>`; a typo is a usage error, checked
/// before any runtime starts.
fn parse_service_value(name: &str, value: &str) -> Result<ServiceTarget, String> {
    match name {
        "fiat-price" => bool_target(name, value).map(ServiceTarget::FiatPrice),
        "update-check" => bool_target(name, value).map(ServiceTarget::UpdateCheck),
        "ipfs-previews" => IpfsPreviews::parse(value)
            .map(ServiceTarget::IpfsPreviews)
            .ok_or_else(|| format!("unknown value {value:?} for {name} (on|off|ask)")),
        other => Err(format!(
            "unknown service {other:?} (fiat-price | update-check | ipfs-previews)"
        )),
    }
}

fn bool_target(name: &str, value: &str) -> Result<bool, String> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("unknown value {other:?} for {name} (on|off)")),
    }
}

/// `price`: the raptoreum price in the configured fiat currency
/// (default `usd`). Decision 1: a failure returns `None` → "—" in human
/// mode, `null` in JSON.
fn cmd_price(cli: &Cli, a: &PriceArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let currency = match guard.run(|c, rt| rt.block_on(c.settings())) {
        Ok(Ok(s)) => s.services.fiat_currency,
        Ok(Err(e)) | Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    let price = match guard.run(|c, rt| rt.block_on(c.fiat_price())) {
        Ok(p) => p,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "price": price.as_ref().map(|p| json!({
                "price": p.price,
                "currency": p.currency,
            })),
        }));
    } else if let Some(p) = price {
        println!("raptoreum/{}: {}", p.currency, p.price);
    } else {
        println!("raptoreum/{currency}: —");
    }
    EXIT_OK
}

/// `update-check`: the latest release (decision 2: GitHub Releases, at
/// most once a day, cached; metadata only, nothing downloaded).
fn cmd_update_check(cli: &Cli, a: &UpdateCheckArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let info = match guard.run(|c, rt| rt.block_on(c.update_info())) {
        Ok(u) => u,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "update": info.as_ref().map(|u| json!({
                "tag": u.tag,
                "url": u.url,
                "newer": u.newer,
            })),
        }));
    } else if let Some(u) = info {
        println!("latest release: {} ({})", u.tag, u.url);
        if u.newer {
            println!("newer than this build ({})", env!("CARGO_PKG_VERSION"));
        } else {
            println!("your build is up to date");
        }
    } else {
        println!("no update information (service disabled or check failed)");
    }
    EXIT_OK
}

/// `services set <name> on|off|ask`: read-modify-write the persisted
/// service settings (decision 4). Argument typos exit with usage before
/// any runtime starts.
fn cmd_services(cli: &Cli, a: &ServicesArgs) -> i32 {
    match &a.action {
        ServicesAction::Set { name, value } => set_service(cli, a.json, name, value),
    }
}

fn set_service(cli: &Cli, json: bool, name: &str, value: &str) -> i32 {
    let target = match parse_service_value(name, value) {
        Ok(t) => t,
        Err(m) => return report_error(&m, json, EXIT_USAGE),
    };
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, json, EXIT_USAGE),
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, json, EXIT_STORE),
    };
    let shown = match guard.run(|c, rt| {
        let mut s = rt.block_on(c.settings())?;
        target.apply(&mut s.services);
        rt.block_on(c.set_settings(s))?;
        Ok(target.shown().to_string())
    }) {
        Ok(Ok(shown)) => shown,
        Ok(Err(e)) | Err(e) => return report_error(&e.to_string(), json, v1_exit_code(&e)),
    };
    if json {
        print_json_line(&json!({ "ok": true, "service": name, "value": shown }));
    } else {
        println!("{name}: {shown}");
    }
    EXIT_OK
}

/// `send`: build the draft with `Core::draft_send`, show it, then confirm
/// — `--yes` or the prompt — and broadcast with `Core::confirm`. The vault
/// password is always required (building the draft needs the unlocked
/// keychain, send.rs), so a missing one is a usage error. A spend is never
/// confirmed by silence: a prompt answered with anything but y/yes (or
/// EOF) leaves the draft unbroadcast and exits 0.
/// P6-V31: the plain sentence of a refused Electrum server (its TLS key no
/// longer matches the pin; rl-core's `electrum_pins::refusal_sentence`, the
/// same words Settings → Network shows), when `ev` carries one. `restore
/// --fast` and `sync --electrum` print it on stderr as it arrives; the
/// refused server was handled like an unreachable one, so the run goes on.
fn cert_refusal_line(ev: &rl_core::api::Event) -> Option<&str> {
    match ev {
        rl_core::api::Event::Warning(rl_core::api::CoreWarning::Message(m))
            if rl_core::electrum_pins::is_refusal_message(m) =>
        {
            Some(m)
        }
        _ => None,
    }
}

/// P6-F002-F1: the user-facing warning texts (`CoreWarning::Message`) on
/// the bus since `events` subscribed. An Unconfirmed broadcast (written to
/// a peer, never echoed within the budget) still returns `Ok`, and its
/// "Sent — waiting for the network to confirm it" rides such an event. The
/// GUI toasts it; the broadcasting commands print it before they exit (the
/// process would end before anything else read the bus). Other events are
/// skipped, and so is a gap a lagged receiver missed.
fn drain_warning_messages(
    events: &mut tokio::sync::broadcast::Receiver<rl_core::api::Event>,
) -> Vec<String> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut out = Vec::new();
    loop {
        match events.try_recv() {
            Ok(rl_core::api::Event::Warning(rl_core::api::CoreWarning::Message(m))) => out.push(m),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    out
}

fn cmd_send(cli: &Cli, a: &SendArgs) -> i32 {
    // P6-F005 (finding 005): a custom rate above the ceiling is a usage
    // error (exit 1) before Core starts — nothing is drafted or
    // broadcast.
    if let Some(rate) = a.fee_rate.filter(|&v| v > MAX_FEE_RATE_SAT_PER_VB) {
        return report_error(&fee_rate_refusal(rate), a.json, EXIT_USAGE);
    }
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let params = Params::for_chain(cli.network.chain());
    let to = match Address::parse(&a.to, &params) {
        Ok(x) => x,
        Err(e) => {
            return report_error(
                &format!("invalid address {}: {e}", a.to),
                a.json,
                EXIT_USAGE,
            );
        }
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // Unlock first: `draft_send` needs the keychain (wrong password ->
    // exit 2 before any draft work).
    // P6-V18: with two-step unlock on, the unlock takes a code too.
    if let Err(code) = unlock_wallet(&guard, password.clone(), a.code.as_deref(), a.json) {
        return code;
    }
    let req = SendRequest {
        to,
        // P6-M4b: `--fee-included` sends the typed amount as the TOTAL
        // (payment + miner fee) out of the recipient's output.
        amount: if a.fee_included {
            SendAmount::FeeIncluded(a.amount_sats)
        } else {
            SendAmount::Sats(a.amount_sats)
        },
        label: a.label.clone(),
        fee_rate_sats_per_vb: a.fee_rate,
        // Futures are a P4 surface (the API refuses them); no flag here.
        future: None,
    };
    let draft = match guard.run(|c, rt| rt.block_on(c.draft_send(req))).flatten() {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    // P6-F005 (finding 005): the miner-fee sanity bound, before confirm.
    if let Err(m) = check_miner_fee(&draft, a.allow_high_fee) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    if !a.json {
        print_draft_human(&draft, &params);
    }
    let confirmed = if a.yes { true } else { ask_confirm(a.json) };
    if !confirmed {
        if a.json {
            print_json_line(&json!({
                "ok": true,
                "draft": draft_json(&draft, &params),
                "confirmed": false,
            }));
        } else {
            println!("send not confirmed (pass --yes to confirm non-interactively)");
        }
        return EXIT_OK;
    }
    // P6-F002-F1: watch the bus across the confirm (see
    // [`drain_warning_messages`]).
    let mut events = guard.run(|c, _rt| c.subscribe()).ok();
    match guard
        .run(|c, rt| rt.block_on(c.confirm(draft.id, password)))
        .flatten()
    {
        Ok(txid) => {
            let warnings = events
                .as_mut()
                .map(drain_warning_messages)
                .unwrap_or_default();
            if a.json {
                let mut out = json!({
                    "ok": true,
                    "draft": draft_json(&draft, &params),
                    "confirmed": true,
                    "txid": txid.to_string(),
                });
                if !warnings.is_empty() {
                    out["warnings"] = json!(warnings);
                }
                print_json_line(&out);
            } else {
                println!("broadcast: {txid}");
                for w in &warnings {
                    println!("{w}");
                }
            }
            EXIT_OK
        }
        Err(e) => report_error(&confirm_error_message(&e), a.json, v1_exit_code(&e)),
    }
}

/// `sweep` (card P4-B5-1, Fable F11): move every imported coin into a
/// fresh address of the HD account — offered, never automatic (PLAN
/// §6.1). Shows the draft, needs confirmation (`--yes` or at the prompt),
/// then broadcasts. On a WIF-only wallet `sweep` refuses: there is no HD
/// account to sweep into (the typed error says so).
fn cmd_sweep(cli: &Cli, a: &SweepArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let params = Params::for_chain(cli.network.chain());
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // Unlock first: `sweep` needs the keychain (HD) or the imported keys
    // (wrong password -> exit 2 before any draft work).
    // P6-V18: with two-step unlock on, the unlock takes a code too.
    if let Err(code) = unlock_wallet(&guard, password.clone(), a.code.as_deref(), a.json) {
        return code;
    }
    let draft = match guard
        .run(|c, rt| rt.block_on(c.sweep(a.to_internal)))
        .flatten()
    {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    // P6-F005 (finding 005): the miner-fee sanity bound, before confirm.
    if let Err(m) = check_miner_fee(&draft, a.allow_high_fee) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    if !a.json {
        print_draft_human(&draft, &params);
    }
    let confirmed = if a.yes { true } else { ask_confirm(a.json) };
    if !confirmed {
        if a.json {
            print_json_line(&json!({
                "ok": true,
                "draft": draft_json(&draft, &params),
                "confirmed": false,
            }));
        } else {
            println!("sweep not confirmed (pass --yes to confirm non-interactively)");
        }
        return EXIT_OK;
    }
    // P6-F002-F1: watch the bus across the confirm (see
    // [`drain_warning_messages`]).
    let mut events = guard.run(|c, _rt| c.subscribe()).ok();
    match guard
        .run(|c, rt| rt.block_on(c.confirm(draft.id, password)))
        .flatten()
    {
        Ok(txid) => {
            let warnings = events
                .as_mut()
                .map(drain_warning_messages)
                .unwrap_or_default();
            if a.json {
                let mut out = json!({
                    "ok": true,
                    "draft": draft_json(&draft, &params),
                    "confirmed": true,
                    "txid": txid.to_string(),
                });
                if !warnings.is_empty() {
                    out["warnings"] = json!(warnings);
                }
                print_json_line(&out);
            } else {
                println!("broadcast: {txid}");
                for w in &warnings {
                    println!("{w}");
                }
            }
            EXIT_OK
        }
        Err(e) => report_error(&confirm_error_message(&e), a.json, v1_exit_code(&e)),
    }
}

// ---------------------------------------------------------------------------
// consolidate (P6-V25, finding 039; consolidation spec §4's V25 row)

/// How often a running consolidation's status is read; a Ctrl-C wakes the
/// wait at once.
const CONSOLIDATION_POLL: Duration = Duration::from_millis(250);

/// P6-X44 (the owner, 11-26): the line after a run that sent at least one
/// transaction of round 1 while its plan had more rounds or (P6-X47b) counted
/// inputs that are not confirmed yet (P6-X44 C4: a stopped or partly refused
/// run too). The GUI's popup says the same words.
const RUN_AGAIN_WARNING: &str = "Warning: Some outputs were below your chosen consolidation \
     threshold. If you want to complete consolidation, you must wait for these transactions to \
     confirm (usually 1 block) and then run the consolidation process again.";

/// P6-X44 (the owner, 11-26, his words): the plan's note when it has more than
/// one round. The GUI's review sheet says the same.
const ONE_RUN_NOTE: &str = "One run will not finish consolidation: some of the new outputs will \
     still be under the threshold. After this run, wait for its transactions to confirm (usually \
     1 block), then run the consolidation tool again.";

/// A `--below` of zero: Core's own text for a zero threshold (spec §2.4),
/// refused before Core starts.
const BELOW_ZERO: &str = "Enter an amount above zero (--below, in satoshi).";

/// `consolidate` (P6-V25): plan an input consolidation and print it; only
/// with `--yes`, sign round 1 and follow the run to its end. P6-X44: a run
/// is one round; when the plan had more, the end prints
/// [`RUN_AGAIN_WARNING`].
///
/// Auth is `send`'s (P6-V18): the password is required (planning reads the
/// unlocked keys, and a watch-only wallet is refused as on Send), and the
/// unlock takes the two-step unlock code where that is on. The unlock opens
/// the spending window, so the confirm right after it needs no second code.
fn cmd_consolidate(cli: &Cli, a: &ConsolidateArgs) -> i32 {
    if a.below == 0 {
        return report_error(BELOW_ZERO, a.json, EXIT_USAGE);
    }
    // P6-F005 (finding 005): a custom rate above the ceiling is a usage
    // error before Core starts (`--allow-high-fee` does not lift it).
    if let Some(rate) = a.fee_rate.filter(|&v| v > MAX_FEE_RATE_SAT_PER_VB) {
        return report_error(&fee_rate_refusal(rate), a.json, EXIT_USAGE);
    }
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let params = Params::for_chain(cli.network.chain());
    let to = match a.to.as_deref() {
        None => None,
        Some(raw) => match Address::parse(raw, &params) {
            Ok(x) => Some(x),
            Err(e) => {
                return report_error(&format!("invalid address {raw}: {e}"), a.json, EXIT_USAGE);
            }
        },
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,
        cli.socks5.as_deref(),
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    if let Err(code) = unlock_wallet(&guard, password.clone(), a.code.as_deref(), a.json) {
        return code;
    }
    // "Unused address" needs no call of its own (spec §2.2): the address
    // Receive shows, the same one until it is paid.
    let destination = if a.unused {
        match guard
            .run(|c, rt| rt.block_on(c.current_receive_address()))
            .flatten()
        {
            Ok(x) => Some(x),
            Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
        }
    } else {
        to
    };
    let req = ConsolidateRequest {
        threshold_sats: a.below,
        destination,
        fee_rate: a.fee_rate,
        allow_high_fee: a.allow_high_fee,
        yes: a.yes,
        json: a.json,
    };
    let calls = CoreCalls {
        guard: &guard,
        ctrl_c: std::cell::OnceCell::new(),
    };
    consolidate_flow(&calls, &req, password, &params, &mut std::io::stdout())
}

/// What `consolidate` asks for once its arguments are checked.
struct ConsolidateRequest {
    threshold_sats: u64,
    destination: Option<Address>,
    fee_rate: Option<u32>,
    allow_high_fee: bool,
    yes: bool,
    json: bool,
}

/// The calls `consolidate` makes after the unlock: [`CoreCalls`] in the
/// command, a scripted run in the unit tests (the runner's statuses stand
/// in for a live run there).
trait ConsolidationCalls {
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
    ) -> Result<ConsolidationPlan, CoreError>;
    fn confirm(&self, plan: PlanId, password: SecretString) -> Result<RunId, CoreError>;
    /// Install the Ctrl-C handler: from here on Ctrl-C means Stop.
    fn listen_for_ctrl_c(&self);
    /// Wait up to `d`; `true` when Ctrl-C was pressed meanwhile.
    fn ctrl_c_within(&self, d: Duration) -> bool;
    fn status(&self) -> Option<ConsolidationStatus>;
    fn stop(&self);
}

/// [`ConsolidationCalls`] over the command's Core.
struct CoreCalls<'g> {
    guard: &'g CoreGuard,
    /// Set once the run exists ([`ctrl_c_listener`]).
    ctrl_c: std::cell::OnceCell<std::sync::mpsc::Receiver<()>>,
}

impl ConsolidationCalls for CoreCalls<'_> {
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
    ) -> Result<ConsolidationPlan, CoreError> {
        self.guard
            .run(|c, rt| rt.block_on(c.plan_consolidation(threshold_sats, destination, fee_rate)))
            .flatten()
    }

    fn confirm(&self, plan: PlanId, password: SecretString) -> Result<RunId, CoreError> {
        self.guard
            .run(|c, rt| rt.block_on(c.confirm_consolidation(plan, password)))
            .flatten()
    }

    fn listen_for_ctrl_c(&self) {
        let _ = self.ctrl_c.set(ctrl_c_listener());
    }

    fn ctrl_c_within(&self, d: Duration) -> bool {
        use std::sync::mpsc::RecvTimeoutError;
        match self.ctrl_c.get().map(|rx| rx.recv_timeout(d)) {
            Some(Ok(())) => true,
            Some(Err(RecvTimeoutError::Timeout)) => false,
            // No handler (it could not be installed): a plain wait, and
            // Ctrl-C keeps the platform default.
            None | Some(Err(RecvTimeoutError::Disconnected)) => {
                std::thread::sleep(d);
                false
            }
        }
    }

    fn status(&self) -> Option<ConsolidationStatus> {
        self.guard
            .run(|c, rt| rt.block_on(c.consolidation_status()))
            .ok()
            .flatten()
    }

    fn stop(&self) {
        // Idempotent, and `Ok` when nothing runs (spec §2.1).
        let _ = self.guard.run(|c, rt| rt.block_on(c.stop_consolidation()));
    }
}

/// Ctrl-C = Stop (consolidation spec §3.3). A small named thread waits on
/// tokio's Ctrl-C signal (SIGINT on Unix, the console handler on Windows)
/// and passes each press on; the run loop then calls Stop, the broadcast in
/// flight finishes, nothing after it is sent, and the command exits when
/// the run reports its end. Once installed, Ctrl-C no longer ends the
/// process. It is installed only after the confirm returned, so a Ctrl-C
/// while the transactions are being signed still ends the process before
/// anything is sent.
fn ctrl_c_listener() -> std::sync::mpsc::Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("ctrl-c".into())
        .spawn(move || {
            let Ok(rt) = Builder::new_current_thread().enable_io().build() else {
                return;
            };
            while rt.block_on(tokio::signal::ctrl_c()).is_ok() {
                if tx.send(()).is_err() {
                    return;
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("warning: Ctrl-C cannot stop this run ({e}); it ends the process instead");
    }
    rx
}

/// The command after the unlock: plan → the fee bound → print → with
/// `--yes` only: confirm, the Ctrl-C handler, follow the run. Returns the
/// exit code. Errors keep the CLI's wording and codes (`v1_exit_code`).
fn consolidate_flow(
    calls: &dyn ConsolidationCalls,
    req: &ConsolidateRequest,
    password: SecretString,
    params: &Params,
    out: &mut dyn Write,
) -> i32 {
    let json = req.json;
    let plan = match calls.plan(req.threshold_sats, req.destination.clone(), req.fee_rate) {
        Ok(p) => p,
        Err(e) => return report_error(&e.to_string(), json, v1_exit_code(&e)),
    };
    // P6-F005 (finding 005): the miner-fee sanity bound, before anything is
    // signed. P6-X44: over round 1, the only round this run signs and sends
    // (a later run plans, and is bounded, on its own).
    let round1 = plan.rounds.first().copied();
    // P6-X61 C1: Core's rule for the "run again" warning (more rounds, or
    // two or more inputs for a next run once the unconfirmed ones confirm);
    // C2: the inputs past this run's cap, named at the end.
    let again = plan.run_again_after();
    let left = plan.left_for_next_run;
    if let Err(m) = check_fee_bound(round1.map_or(0, |r| r.fee_sats), req.allow_high_fee) {
        return report_error(&m, json, EXIT_USAGE);
    }
    // Without `--yes`, or with nothing to combine, the plan is all: nothing
    // is signed or sent.
    let id = match plan.id {
        Some(id) if req.yes => id,
        _ => {
            if json {
                json_out(
                    out,
                    &json!({
                        "event": "plan",
                        "ok": true,
                        "confirmed": false,
                        "plan": plan_json(&plan, params),
                    }),
                );
            } else {
                print_plan_human(out, &plan, params);
                if plan.id.is_some() {
                    line_out(
                        out,
                        "not started: nothing was signed or sent (pass --yes to sign and send)",
                    );
                }
            }
            return EXIT_OK;
        }
    };
    if !json {
        print_plan_human(out, &plan, params);
    }
    let run = match calls.confirm(id, password) {
        Ok(r) => r,
        Err(e) => {
            return report_error(
                &consolidate_confirm_error_message(&e),
                json,
                v1_exit_code(&e),
            );
        }
    };
    calls.listen_for_ctrl_c();
    if json {
        json_out(
            out,
            &json!({
                "event": "plan",
                "ok": true,
                "confirmed": true,
                "run": run.0,
                "plan": plan_json(&plan, params),
            }),
        );
    } else {
        line_out(
            out,
            &format!(
                "signed {} transaction(s); sending. Ctrl-C stops: the transaction being sent \
                 finishes, nothing after it is sent",
                round1.map_or(0, |r| r.txs)
            ),
        );
    }
    follow_run(calls, json, again, left, out)
}

/// Follow a confirmed run to its end: one line per progress change, Stop
/// on the first Ctrl-C, the end line, then [`consolidation_exit_code`].
/// `again`: the plan's [`ConsolidationPlan::run_again_after`] (P6-X44,
/// P6-X47b, P6-X61: a run that sent anything then ends with
/// [`RUN_AGAIN_WARNING`]); `left`: its `left_for_next_run` (P6-X61 C2).
fn follow_run(
    calls: &dyn ConsolidationCalls,
    json: bool,
    again: bool,
    left: u32,
    out: &mut dyn Write,
) -> i32 {
    let mut last: Option<ConsolidationProgress> = None;
    let mut stopping = false;
    loop {
        let Some(status) = calls.status() else {
            // The run went with its Core: nothing more is sent.
            return report_error(
                "the input consolidation ended without a result; `history` shows what was sent",
                json,
                EXIT_STORE,
            );
        };
        if let Some(end) = status.progress.end {
            print_end(out, &status, end, again, left, json);
            return consolidation_exit_code(end);
        }
        if last != Some(status.progress) {
            if json {
                json_out(
                    out,
                    &json!({ "event": "progress", "progress": progress_json(&status.progress) }),
                );
            } else {
                line_out(out, &progress_text(&status.progress));
            }
            last = Some(status.progress);
        }
        if calls.ctrl_c_within(CONSOLIDATION_POLL) && !stopping {
            stopping = true;
            calls.stop();
            if json {
                json_out(out, &json!({ "event": "stopping" }));
            } else {
                line_out(
                    out,
                    "stopping: the transaction being sent finishes; nothing after it is sent",
                );
            }
        }
    }
}

/// Exit 0 when every transaction was sent (`Completed`); 3 for a run that
/// was stopped, partly sent, or not sent at all.
fn consolidation_exit_code(end: ConsolidationEnd) -> i32 {
    match end {
        ConsolidationEnd::Completed => EXIT_OK,
        ConsolidationEnd::Stopped | ConsolidationEnd::Partial | ConsolidationEnd::Failed => {
            EXIT_STORE
        }
    }
}

/// One line on `out` (a closed pipe is not an error worth a panic).
fn line_out(out: &mut dyn Write, s: &str) {
    let _ = writeln!(out, "{s}");
}

/// One strict JSON object on its own line on `out`.
fn json_out(out: &mut dyn Write, v: &Value) {
    match serde_json::to_string(v) {
        Ok(s) => line_out(out, &s),
        Err(_) => eprintln!("error: internal JSON serialization failure"),
    }
}

/// One human progress line: the counts. P6-X44: a run is one round and
/// waits for no block, so there is no round number and no countdown.
fn progress_text(p: &ConsolidationProgress) -> String {
    let mut s = format!("sending: {} of {} sent", p.sent, p.total);
    if p.not_accepted > 0 {
        s.push_str(&format!(", {} not accepted", p.not_accepted));
    }
    if p.not_sent > 0 {
        s.push_str(&format!(", {} not sent", p.not_sent));
    }
    s
}

fn end_name(e: ConsolidationEnd) -> &'static str {
    match e {
        ConsolidationEnd::Completed => "completed",
        ConsolidationEnd::Stopped => "stopped",
        ConsolidationEnd::Partial => "partial",
        ConsolidationEnd::Failed => "failed",
    }
}

fn tx_state_name(s: ConsolidationTxState) -> &'static str {
    match s {
        ConsolidationTxState::Queued => "queued",
        ConsolidationTxState::Sent => "sent",
        ConsolidationTxState::Confirmed => "confirmed",
        ConsolidationTxState::TimedOut => "timed_out",
        ConsolidationTxState::NotAccepted => "not_accepted",
        ConsolidationTxState::NotSent => "not_sent",
    }
}

fn progress_json(p: &ConsolidationProgress) -> Value {
    json!({
        "run": p.run.0,
        "round": p.round,
        "rounds": p.rounds,
        "total": p.total,
        "sent": p.sent,
        "confirmed": p.confirmed,
        "not_accepted": p.not_accepted,
        "not_sent": p.not_sent,
        "coins_combined": p.coins_combined,
        "coins_unchanged": p.coins_unchanged,
        "next_block_eta_unix": p.next_block_eta_unix,
        "end": p.end.map(end_name),
        "fee_too_low": p.fee_too_low,
    })
}

fn plan_json(p: &ConsolidationPlan, params: &Params) -> Value {
    let rounds: Vec<Value> = p
        .rounds
        .iter()
        .zip(1u32..)
        .map(|(r, n)| json!({ "round": n, "txs": r.txs, "inputs": r.inputs, "fee_sats": r.fee_sats }))
        .collect();
    json!({
        "id": p.id.map(|i| i.0),
        "threshold_sats": p.threshold_sats,
        "destination": p.destination.display(params),
        "destination_label": p.destination_label,
        "fee_rate_sats_per_vb": p.fee_rate_sats_per_vb,
        "coins": p.coins,
        "total_in_sats": p.total_in_sats,
        "total_fee_sats": p.total_fee_sats,
        "rounds": rounds,
        "result_coins": p.result_coins,
        "skipped_uneconomic": p.skipped_uneconomic,
        "skipped_unconfirmed": p.skipped_unconfirmed,
        "left_for_next_run": p.left_for_next_run,
        "remaining_under_threshold": p.remaining_under_threshold,
        "empty": p.empty.map(|e| match e {
            ConsolidationEmpty::NoCoins => "no_coins",
            ConsolidationEmpty::OneCoin => "one_coin",
        }),
    })
}

/// The plan in human mode: the destination, this run's transactions,
/// inputs and fee (round 1 of the plan, P6-X44), what is left out and why,
/// and, when the plan has more rounds, that a second run is needed (named
/// before anything is signed).
fn print_plan_human(out: &mut dyn Write, p: &ConsolidationPlan, params: &Params) {
    let dest = match &p.destination_label {
        Some(l) => format!("{} ({l})", p.destination.display(params)),
        None => p.destination.display(params),
    };
    line_out(out, "input consolidation plan:");
    line_out(
        out,
        &format!("  coins under:  {} RTM", rtm(p.threshold_sats)),
    );
    line_out(out, &format!("  destination:  {dest}"));
    line_out(
        out,
        &format!("  fee rate:     {} sat/vB", p.fee_rate_sats_per_vb),
    );
    match p.empty {
        Some(ConsolidationEmpty::NoCoins) => line_out(
            out,
            "  nothing to combine: no confirmed coin under that amount is worth combining",
        ),
        Some(ConsolidationEmpty::OneCoin) => line_out(
            out,
            "  nothing to combine: only one coin is under that amount",
        ),
        None => {
            line_out(
                out,
                &format!(
                    "  combines:     {} coins, {} RTM",
                    p.coins,
                    rtm(p.total_in_sats)
                ),
            );
            // P6-X44: the run is round 1; its outputs are the result.
            let (txs, inputs, fee) = p
                .rounds
                .first()
                .map_or((0, 0, 0), |r| (r.txs, r.inputs, r.fee_sats));
            line_out(
                out,
                &format!("  this run:     {txs} transaction(s), {inputs} inputs"),
            );
            line_out(
                out,
                &format!("  fee:          {fee} sat ({} RTM)", rtm(fee)),
            );
            line_out(
                out,
                &format!(
                    "  result:       {txs} coin(s), {} RTM",
                    rtm(p.total_in_sats.saturating_sub(fee))
                ),
            );
        }
    }
    let more_rounds = p.rounds.len() > 1;
    for (n, why) in [
        (p.skipped_uneconomic, "cost more to spend than they hold"),
        (p.skipped_unconfirmed, "are not confirmed yet"),
        (
            p.left_for_next_run,
            "are past this run's limit of 100 transactions: run it again afterwards",
        ),
        (
            // With more rounds the note below says it.
            if more_rounds {
                0
            } else {
                p.remaining_under_threshold
            },
            "stay under the amount after this run",
        ),
    ] {
        if n > 0 {
            line_out(out, &format!("  left out:     {n} coin(s) {why}"));
        }
    }
    if more_rounds {
        line_out(out, ONE_RUN_NOTE);
    }
}

/// The end in both modes: the counts, the last refusal, and the fee hint
/// when a refusal looked like "fee too low" (the GUI's "Plan again at
/// Priority"). P6-X44: [`RUN_AGAIN_WARNING`] last, when the plan had more
/// rounds and this run sent at least one transaction, whatever its end
/// (P6-X44 C4: a stopped or partly refused run leaves outputs under the
/// threshold too) (`--json`: the end object's `warning`, else `null`).
/// P6-X47b (the owner, 11-26, P6-X44-d1 F4): also after a one-round run while
/// the plan counted inputs that are not confirmed yet; P6-X61 C1: only when
/// they and this run's outputs under the threshold make two or more — Core's
/// [`ConsolidationPlan::run_again_after`], passed as `again`. P6-X61 C2:
/// with inputs left past this run's cap (`left`), the line after the head
/// says so in the plan summary's words (`--json`: `left_for_next_run`).
fn print_end(
    out: &mut dyn Write,
    s: &ConsolidationStatus,
    end: ConsolidationEnd,
    again: bool,
    left: u32,
    json: bool,
) {
    let p = &s.progress;
    let warning = (again && p.sent > 0).then_some(RUN_AGAIN_WARNING);
    if json {
        let txs: Vec<Value> = s
            .txs
            .iter()
            .map(|t| {
                json!({
                    "round": t.round,
                    "txid": t.txid.to_string(),
                    "inputs": t.inputs,
                    "fee_sats": t.fee_sats,
                    "state": tx_state_name(t.state),
                })
            })
            .collect();
        json_out(
            out,
            &json!({
                "event": "end",
                "ok": end == ConsolidationEnd::Completed,
                "code": consolidation_exit_code(end),
                "end": end_name(end),
                "progress": progress_json(p),
                "txs": txs,
                "last_reason": s.last_reason,
                "left_for_next_run": left,
                "warning": warning,
            }),
        );
        return;
    }
    let head = match end {
        ConsolidationEnd::Completed => format!(
            "done: every transaction was sent ({} of {}); {} coins combined",
            p.sent, p.total, p.coins_combined
        ),
        ConsolidationEnd::Stopped => format!(
            "stopped: {} of {} sent, {} not sent; {} coins combined, {} unchanged",
            p.sent, p.total, p.not_sent, p.coins_combined, p.coins_unchanged
        ),
        ConsolidationEnd::Partial => format!(
            "partly done: {} of {} sent, {} not accepted, {} not sent; {} coins combined, {} \
             unchanged",
            p.sent, p.total, p.not_accepted, p.not_sent, p.coins_combined, p.coins_unchanged
        ),
        ConsolidationEnd::Failed => format!(
            "not done: nothing was sent; {} coins unchanged",
            p.coins_unchanged
        ),
    };
    line_out(out, &head);
    if left > 0 {
        line_out(out, &left_for_next_run(left));
    }
    if let Some(r) = &s.last_reason {
        line_out(out, &format!("last refusal: {r}"));
    }
    if p.fee_too_low {
        // P6-X06 (finding 207): the Priority rate is Core's preset (P6-V06),
        // never a copy.
        let [_, priority] = rl_core::api::FEE_PRESETS_SAT_PER_VB;
        line_out(
            out,
            &format!(
                "the network refused a transaction as paying too little fee: plan again with a \
                 higher --fee-rate (priority is {priority} sat/vB)"
            ),
        );
    }
    if let Some(w) = warning {
        line_out(out, w);
    }
}

/// P6-X61 C2: the inputs a run capped at 100 transactions left for the next
/// one, in the GUI plan summary's words.
fn left_for_next_run(n: u32) -> String {
    if n == 1 {
        "1 input is left for the next run.".to_string()
    } else {
        format!("{n} inputs are left for the next run.")
    }
}

/// `future send` (card P4-B1-2): exactly the `send` flow with a type-7
/// `asset send` (P4-B3-2, spec 06 §6.8): draft the asset transfer through
/// `Core::draft_asset_send` — the verified-metadata gate runs first
/// (PLAN §6.8), then coin selection and the RTM-only fee — print the
/// draft, confirm (`--yes` or at the prompt) and broadcast like `send`.
fn cmd_asset_send(cli: &Cli, a: &AssetSendArgs) -> i32 {
    // P6-F005 (finding 005): a custom rate above the ceiling is a usage
    // error (exit 1) before Core starts — nothing is drafted or
    // broadcast.
    if let Some(rate) = a.fee_rate.filter(|&v| v > MAX_FEE_RATE_SAT_PER_VB) {
        return report_error(&fee_rate_refusal(rate), a.json, EXIT_USAGE);
    }
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let amount_base = match parse_asset_amount(&a.amount) {
        Ok(x) => x,
        Err(m) => return report_error(&format!("invalid amount: {m}"), a.json, EXIT_USAGE),
    };
    let params = Params::for_chain(cli.network.chain());
    let to = match Address::parse(&a.to, &params) {
        Ok(x) => x,
        Err(e) => {
            return report_error(
                &format!("invalid address {}: {e}", a.to),
                a.json,
                EXIT_USAGE,
            );
        }
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // P4F-5 decision 3: the verified-only send rule — refuse early with
    // an actionable message when the asset has no cached metadata row yet
    // or its source is not `Verified` (the wallet gate would refuse the
    // draft anyway; this names the fix before any draft work).
    let meta_source = guard
        .run(|c, rt| rt.block_on(c.asset_meta_source(&a.asset)))
        .ok()
        .flatten();
    if meta_source != Some(MetaSource::Verified) {
        return report_error(
            &format!(
                "metadata not verified yet: run `rl-cli asset resolve {}` (or turn on Electrum)",
                a.asset
            ),
            a.json,
            EXIT_STORE,
        );
    }
    // Unlock first: drafting needs the keychain (wrong password -> exit 2
    // before any draft work).
    // P6-V18: with two-step unlock on, the unlock takes a code too.
    if let Err(code) = unlock_wallet(&guard, password.clone(), a.code.as_deref(), a.json) {
        return code;
    }
    // The name/decimals line for the human view (None when the holding is
    // not in the ledger yet — the verified-metadata gate still applies).
    let asset_info = guard
        .run(|c, rt| rt.block_on(c.assets()))
        .ok()
        .and_then(|list| list.into_iter().find(|ab| ab.asset_id == a.asset));
    let req = AssetSendRequest {
        to,
        asset_id: a.asset.clone(),
        amount: amount_base,
        unique_ids: a.unique_id.clone(),
        fee_rate_sats_per_vb: a.fee_rate,
    };
    let draft = match guard
        .run(|c, rt| rt.block_on(c.draft_asset_send(req)))
        .flatten()
    {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    // P6-F005 (finding 005): the miner-fee sanity bound, before confirm.
    if let Err(m) = check_miner_fee(&draft, a.allow_high_fee) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    if !a.json {
        match &asset_info {
            Some(ab) => {
                let name = ab
                    .meta
                    .as_ref()
                    .map(|m| m.name.as_str())
                    .unwrap_or("unknown");
                let decimals = match ab.meta.as_ref().map(|m| m.decimals) {
                    Some(d) => d.to_string(),
                    None => "unknown".to_string(),
                };
                println!("asset:   {} ({name}, {decimals} decimals)", a.asset);
            }
            None => println!("asset:   {}", a.asset),
        }
        if a.unique_id.is_empty() {
            println!("sending: {} units", a.amount);
        } else {
            println!(
                "sending: {} unique id(s) ({})",
                a.unique_id.len(),
                a.unique_id
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        print_draft_human(&draft, &params);
    }
    let confirmed = if a.yes { true } else { ask_confirm(a.json) };
    if !confirmed {
        if a.json {
            print_json_line(&json!({
                "ok": true,
                "draft": draft_json(&draft, &params),
                "confirmed": false,
            }));
        } else {
            println!("send not confirmed (pass --yes to confirm non-interactively)");
        }
        return EXIT_OK;
    }
    // P6-F002-F1: watch the bus across the confirm (see
    // [`drain_warning_messages`]).
    let mut events = guard.run(|c, _rt| c.subscribe()).ok();
    match guard
        .run(|c, rt| rt.block_on(c.confirm(draft.id, password)))
        .flatten()
    {
        Ok(txid) => {
            let warnings = events
                .as_mut()
                .map(drain_warning_messages)
                .unwrap_or_default();
            if a.json {
                let mut out = json!({
                    "ok": true,
                    "draft": draft_json(&draft, &params),
                    "confirmed": true,
                    "txid": txid.to_string(),
                });
                if !warnings.is_empty() {
                    out["warnings"] = json!(warnings);
                }
                print_json_line(&out);
            } else {
                println!("broadcast: {txid}");
                for w in &warnings {
                    println!("{w}");
                }
            }
            EXIT_OK
        }
        Err(e) => report_error(&confirm_error_message(&e), a.json, v1_exit_code(&e)),
    }
}

/// `asset resolve <id>` (P4F-5 decision 2): run the metadata ladder's
/// Electrum rung once for one asset id, cache the result in the wallet
/// database, and print what the rung said. Works with `sync --electrum`
/// off — this command starts its own run with Electrum on (the curated
/// servers, or the `--electrum-server` overrides; `--socks5` routes the
/// connections). No vault needed: nothing here touches keys.
///
/// A wallet that has not synced yet (no chain store) cannot prove the
/// payload, so the ladder falls through to a `raw` row: the id is cached
/// without metadata and a later `sync --electrum` verifies it for real.
fn cmd_asset_resolve(cli: &Cli, a: &AssetResolveArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    if a.asset.len() != 64 || !a.asset.chars().all(|c| c.is_ascii_hexdigit()) {
        return report_error(
            &format!("invalid asset id: {} (expected 64 hex chars)", a.asset),
            a.json,
            EXIT_USAGE,
        );
    }
    let servers: Vec<String> = if a.electrum_server.is_empty() {
        CURATED_ELECTRUM_SERVERS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        a.electrum_server.clone()
    };
    // Electrum on by construction (decision 2); no live side — resolving
    // one id needs no peer connection.
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        Some(servers.as_slice()),
        cli.socks5.as_deref(),
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let _guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // SYNC: builds its own current-thread runtime (do not nest it under
    // the guard's).
    let meta = match rl_core::spv::spv_resolve_asset(&a.asset) {
        Ok(m) => m,
        Err(e) => return report_error(&e.to_string(), a.json, EXIT_STORE),
    };
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "asset_id": meta.asset_id,
            "name": meta.name,
            "decimals": meta.decimals,
            "unique": meta.unique,
            "source": meta.source.as_str(),
        }));
    } else {
        let name = if meta.name.is_empty() {
            "unknown"
        } else {
            &meta.name
        };
        let decimals = meta
            .decimals
            .map(|d| d.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        println!("asset:    {}", meta.asset_id);
        println!("name:     {name}");
        println!("decimals: {decimals}");
        println!("unique:   {}", meta.unique);
        println!("source:   {}", meta.source.as_str());
    }
    EXIT_OK
}

/// `future send` (card P4-B1-2): exactly the `send` flow with a type-7
/// wrapper — the special fee comes from spork 22 (refused typed when the
/// sporks phase hasn't run), the draft shows it on top of the miner fee,
/// and the unlock rule is printed above the draft.
fn cmd_future_send(cli: &Cli, a: &FutureSendArgs) -> i32 {
    // P6-F005 (finding 005): a custom rate above the ceiling is a usage
    // error (exit 1) before Core starts — nothing is drafted or
    // broadcast.
    if let Some(rate) = a.fee_rate.filter(|&v| v > MAX_FEE_RATE_SAT_PER_VB) {
        return report_error(&fee_rate_refusal(rate), a.json, EXIT_USAGE);
    }
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let password = match vault_password(a.password.as_deref(), a.password_file.as_deref()) {
        // P6-W1: kept Zeroizing (SecretString) until the API call consumes it.
        Ok(p) => p,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let params = Params::for_chain(cli.network.chain());
    let to = match Address::parse(&a.to, &params) {
        Ok(x) => x,
        Err(e) => {
            return report_error(
                &format!("invalid address {}: {e}", a.to),
                a.json,
                EXIT_USAGE,
            );
        }
    };
    // Unlock triggers (P4F-1): `--after-blocks` is a block count clamped
    // to 0..=i32::MAX by clap (a bigger count would wrap negative and
    // DISABLE the trigger in Core — finding 003); `--after-time` is an
    // instant converted to the DURATION Core's relative lockTime needs —
    // `instant − now` — so the coin unlocks a few minutes after the
    // given date (Core counts from the confirming block's time,
    // tx_verify.cpp:109-111). An absent pair falls through to the API's
    // typed refusal after the wallet starts.
    let maturity = a.after_blocks.map(|n| n as i32); // clap range-clamped
    let now = now_unix();
    let lock_time: Option<i32> = match a.after_time.as_deref() {
        None => None,
        Some(s) => match after_time_to_lock(s, now) {
            Ok(d) => Some(d),
            Err(m) => return report_error(&m, a.json, EXIT_USAGE),
        },
    };
    // The long-lock tiers stack (P4F-1): `--allow-long-lock` lifts the
    // one-year ceiling, both flags lift the ten-year ceiling, and
    // `--allow-very-long-lock` alone is a usage error. They apply with
    // or without `--yes` (confirmation stays orthogonal — it gates the
    // broadcast, not the guard).
    let long_lock = match resolve_long_lock(a.allow_long_lock, a.allow_very_long_lock) {
        Ok(t) => t,
        Err(m) => return report_error(&m, a.json, EXIT_USAGE),
    };
    let (core, driver) = match start_core(
        &data_dir,
        cli.network,
        false,
        None,                  // Electrum stays off (P4-A1-3): only `restore --fast` enables it
        cli.socks5.as_deref(), // P4F-8: every command honours --socks5
        cli.connect.clone(),
    ) {
        Ok(cd) => cd,
        Err(e) => return report_start_error(&e, a.json, v1_exit_code(&e)),
    };
    let guard = match CoreGuard::new(core, driver) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // Unlock first: `draft_send` needs the keychain (wrong password ->
    // exit 2 before any draft work).
    // P6-V18: with two-step unlock on, the unlock takes a code too.
    if let Err(code) = unlock_wallet(&guard, password.clone(), a.code.as_deref(), a.json) {
        return code;
    }
    let req = SendRequest {
        to,
        amount: SendAmount::Sats(a.amount),
        label: a.label.clone(),
        fee_rate_sats_per_vb: a.fee_rate,
        future: Some(FutureParams {
            maturity,
            lock_time,
            long_lock,
            updatable_by_destination: false,
        }),
    };
    let draft = match guard.run(|c, rt| rt.block_on(c.draft_send(req))).flatten() {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if !a.json {
        print_future_unlock_rule(a, lock_time, now);
        print_draft_human(&draft, &params);
    }
    let confirmed = if a.yes { true } else { ask_confirm(a.json) };
    if !confirmed {
        if a.json {
            print_json_line(&json!({
                "ok": true,
                "draft": draft_json(&draft, &params),
                "confirmed": false,
            }));
        } else {
            println!("future send not confirmed (pass --yes to confirm non-interactively)");
        }
        return EXIT_OK;
    }
    // P6-F002-F1: watch the bus across the confirm (see
    // [`drain_warning_messages`]).
    let mut events = guard.run(|c, _rt| c.subscribe()).ok();
    match guard
        .run(|c, rt| rt.block_on(c.confirm(draft.id, password)))
        .flatten()
    {
        Ok(txid) => {
            let warnings = events
                .as_mut()
                .map(drain_warning_messages)
                .unwrap_or_default();
            if a.json {
                let mut out = json!({
                    "ok": true,
                    "draft": draft_json(&draft, &params),
                    "confirmed": true,
                    "txid": txid.to_string(),
                });
                if !warnings.is_empty() {
                    out["warnings"] = json!(warnings);
                }
                print_json_line(&out);
            } else {
                println!("broadcast: {txid}");
                for w in &warnings {
                    println!("{w}");
                }
            }
            EXIT_OK
        }
        Err(e) => report_error(&confirm_error_message(&e), a.json, v1_exit_code(&e)),
    }
}

/// The unlock rule line(s) above the draft in human mode: the amount and
/// each requested trigger (`None` triggers are omitted). The time trigger
/// shows the DURATION ("unlocks 30 days after it confirms") plus the
/// ESTIMATED unlock instant — `now + lock_time` for this draft (a
/// confirmed future would use its `confirmed_time` — see the `future
/// list` display; never `fmt_unix_utc(lock_time)`, which prints the
/// duration as if it were an epoch instant — finding 001).
fn print_future_unlock_rule(a: &FutureSendArgs, lock_time: Option<i32>, now: i64) {
    println!("future to {}: {} sat ({})", a.to, a.amount, rtm(a.amount));
    let mut rules: Vec<String> = Vec::new();
    if let Some(n) = a.after_blocks {
        rules.push(format!("{n} blocks (maturity)"));
    }
    if let Some(t) = lock_time {
        rules.push(format!(
            "{} after it confirms (unlocks ~{})",
            fmt_duration_h(t as i64),
            fmt_unix_utc(now + t as i64)
        ));
    }
    if rules.is_empty() {
        rules.push("(none — the API will refuse this draft)".into());
    }
    println!("  unlock:    after {}", rules.join(" or "));
}

/// `future list` (card P4-B1-2): the ledger's future locks at the current
/// tip, each with its unlock countdown. Read-only: no vault password, no
/// unlock — the same read path as `balance`.
fn cmd_future_list(cli: &Cli, a: &FutureListArgs) -> i32 {
    // P6-V04-F1: read-only, so no lock: it answers beside the GUI or
    // `sync --follow`.
    let w = match open_read_only(cli, a.json) {
        Ok(w) => w,
        Err(code) => return code,
    };
    let snap = w.snapshot();
    let locks = match w.futures() {
        Ok(l) => l,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    let now = now_unix();
    let tip = snap.tip_height;
    if a.json {
        let rows: Vec<Value> = locks
            .iter()
            .map(|l| {
                json!({
                    "txid": l.txid.to_string(),
                    "amount_sats": l.amount_sats,
                    "amount_rtm": rtm(l.amount_sats),
                    "maturity": l.maturity,
                    "lock_time": l.lock_time,
                    "confirmed_height": l.confirmed_height,
                    "confirmed_time": l.confirmed_time,
                    "spendable": l.spendable,
                    "direction": direction_str(l.direction),
                    "recipient": l.recipient.as_deref(),
                    "countdown": lock_countdown(l, tip, now),
                })
            })
            .collect();
        print_json_line(&json!({
            "ok": true,
            "tip_height": tip,
            "locks": rows,
        }));
    } else if locks.is_empty() {
        println!("no future locks");
    } else {
        println!("tip: {tip}");
        for l in &locks {
            // P6-FUT-1: an outgoing row is a future we sent for another
            // address — name the recipient in the header.
            match l.direction {
                FutureDirection::Incoming => println!(
                    "{}: {} sat ({}) locked",
                    l.txid,
                    l.amount_sats,
                    rtm(l.amount_sats)
                ),
                FutureDirection::Outgoing => println!(
                    "{}: {} sat ({}) locked for {}",
                    l.txid,
                    l.amount_sats,
                    rtm(l.amount_sats),
                    l.recipient.as_deref().unwrap_or("?")
                ),
            }
            let cd = lock_countdown(l, tip, now);
            if cd.is_null() {
                println!("  status:    spendable (a trigger has fired)");
                continue;
            }
            let obj = cd.as_object().cloned().unwrap_or_default();
            if obj.is_empty() {
                println!("  status:    unknown trigger (stays locked)");
                continue;
            }
            if let Some(b) = obj.get("blocks_left").and_then(Value::as_u64) {
                println!(
                    "  maturity:  {} blocks (confirmed @ {}) — {b} blocks left",
                    l.maturity.unwrap_or(-1),
                    l.confirmed_height
                        .map(|h| h.to_string())
                        .unwrap_or_else(|| "?".into()),
                );
            }
            if let Some(s) = obj.get("seconds_left").and_then(Value::as_i64) {
                let t = l.lock_time.unwrap_or(-1);
                // P4F-1: the duration in human form plus the ESTIMATED unlock
                // instant, `confirmed_time + lock_time` — the trigger is a
                // relative duration (never an epoch instant).
                let est = l
                    .confirmed_time
                    .map(|ct| format!(", unlocks ~{}", fmt_unix_utc(ct + t as i64)));
                println!(
                    "  time:      {} ({}) after confirmation (confirmed @ {}) — {s} s left{}",
                    t,
                    fmt_duration_h(t as i64),
                    l.confirmed_time
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "?".into()),
                    est.unwrap_or_default()
                );
            }
        }
    }
    EXIT_OK
}

/// The `direction` JSON value (P6-FUT-1): `incoming` = our locked coin,
/// `outgoing` = a future we sent for another address.
fn direction_str(d: FutureDirection) -> &'static str {
    match d {
        FutureDirection::Incoming => "incoming",
        FutureDirection::Outgoing => "outgoing",
    }
}

/// The per-lock countdown as a JSON object: `{"blocks_left": N}` and/or
/// `{"seconds_left": N}` — one entry per enabled trigger that has not
/// fired yet. `null` when the lock is already spendable (either trigger
/// fired — `queries::futures` reads `spendable` from the ledger's one
/// rule, P4-B1-F3) or when no trigger decoded (unknown payload: the lock
/// stays locked, and no countdown can be shown).
///
/// `blocks_left` is `(h + m) − (tip + 1)`, saturating at 0: the
/// ledger's block trigger `(tip + 1) − h ≥ m` counted down, so it hits 0
/// exactly on the block the ledger matures the coin — one block less
/// than the pre-F3 formula `h + m − tip`, which ran one block high.
/// `seconds_left` is `confirmed_time + lock_time − now` (saturating at
/// 0) with the same `confirmed_time` the ledger uses (the recorded
/// header time when known, else the stored time). `now` is the wall
/// clock: the ledger additionally caps it by its newest recorded header
/// time (`effective_now`), but that cap is not reachable from the CLI
/// through the frozen api.rs surface, so the display runs on the raw
/// clock. When the two disagree (a chain whose recorded times run
/// behind the wall clock), the spendable flag — which comes from the
/// ledger — still decides when the countdown turns `null`.
fn lock_countdown(l: &FutureLock, tip: u32, now: i64) -> Value {
    if l.spendable {
        return Value::Null;
    }
    let mut cd = serde_json::Map::new();
    if let (Some(m), Some(h)) = (l.maturity, l.confirmed_height)
        && m >= 0
    {
        let left = (h as u64 + m as u64).saturating_sub((tip as u64).saturating_add(1));
        cd.insert("blocks_left".into(), Value::from(left));
    }
    if let (Some(t), Some(at)) = (l.lock_time, l.confirmed_time)
        && t >= 0
    {
        let left = (at + t as i64).saturating_sub(now);
        cd.insert("seconds_left".into(), Value::from(left.max(0)));
    }
    Value::Object(cd)
}

/// `--after-time` (card P4-B1-2): Unix seconds, or an ISO-8601
/// date/time — naive values read as UTC. No date library in the dep
/// allowlist, so the calendar is Howard Hinnant's days-from-civil walk
/// (validated: `civil_from_days(0)` == 1970-01-01, see tests).
fn parse_after_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return t.parse::<i64>().ok().filter(|v| *v >= 0);
    }
    let (date_part, rest) = match t.split_once(['T', 't', ' ']) {
        Some((d, r)) => (d, r),
        None => (t, ""),
    };
    let mut dp = date_part.split('-');
    let year = dp.next()?.parse::<i64>().ok()?;
    let month = dp.next()?.parse::<u32>().ok()?;
    let day = dp.next()?.parse::<u32>().ok()?;
    if !(1..=12).contains(&month) || !((1..=days_in_month(year, month)).contains(&day)) {
        return None;
    }
    let mut offset_secs = 0i64;
    // `find` keeps the separator: the sign char is part of the offset
    // ("-05:00"), while a `Z` marks an empty offset (junk after the `Z`
    // is refused below).
    let (clock, off) = match rest.find(['Z', 'z', '+', '-']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let off = if off.starts_with(['Z', 'z']) {
        if off[1..].trim().is_empty() { "" } else { off }
    } else {
        off
    };
    let (h, mi, se) = if clock.is_empty() {
        (0i64, 0i64, 0i64)
    } else {
        let mut cp = clock.split(':');
        let h = cp.next()?.parse::<i64>().ok()?;
        let mi = cp.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        let se = cp
            .next()
            .and_then(|x| {
                let whole = x.split_once('.').map(|(w, _f)| w).unwrap_or(x);
                whole.parse::<i64>().ok()
            })
            .unwrap_or(0);
        (h, mi, se)
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=59).contains(&se) {
        return None;
    }
    if !off.is_empty() {
        let neg = off.starts_with('-');
        let od = off.trim_start_matches(['+', '-']);
        let (oh, om) = match od.split_once(':') {
            Some((a, b)) => (a.parse::<i64>().ok()?, b.parse::<i64>().ok()?),
            None => (od.parse::<i64>().ok()?, 0),
        };
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        offset_secs = oh * 3600 + om * 60;
        if neg {
            offset_secs = -offset_secs;
        }
    }
    // A positive offset means local time runs ahead: 12:00+02:00 is
    // 10:00Z. The civil math below treats the fields as UTC.
    Some(
        days_from_civil(year, month as i64, day as i64) * 86400 + h * 3600 + mi * 60 + se
            - offset_secs,
    )
}

/// `--after-time` (P4F-1, finding 001): an instant (Unix seconds or
/// ISO-8601) converted to the DURATION Core's relative `lockTime` needs —
/// `instant − now`. Core counts from the confirming block's time
/// (tx_verify.cpp:109-111), so the coin unlocks a few minutes AFTER the
/// given instant. An instant at or before `now` ("in the past") is
/// refused, and a duration beyond i32::MAX (the trigger is i32 seconds)
/// overflows the v0 payload.
fn after_time_to_lock(s: &str, now: i64) -> Result<i32, String> {
    let instant = parse_after_time(s)
        .ok_or_else(|| format!("invalid --after-time {s} (Unix seconds or ISO-8601)"))?;
    let duration = instant - now;
    if duration <= 0 {
        return Err(format!(
            "--after-time {s} is in the past ({}, now is {}); pass a later time",
            fmt_unix_utc(instant),
            fmt_unix_utc(now)
        ));
    }
    if duration > i32::MAX as i64 {
        return Err(format!(
            "--after-time {s} is {duration} s ahead of now — beyond the i32 trigger maximum ({})",
            i32::MAX
        ));
    }
    Ok(duration as i32)
}

/// The `--allow-long-lock` / `--allow-very-long-lock` pair (P4F-1):
/// `--allow-long-lock` alone lifts the one-year tier, both flags lift the
/// ten-year tier, and `--allow-very-long-lock` alone is a usage error —
/// the tiers stack, so the ten-year tier always implies the one-year
/// tier (the owner, 11-07: a double override for 10 years).
fn resolve_long_lock(allow_long: bool, allow_very_long: bool) -> Result<LongLockOverride, String> {
    match (allow_long, allow_very_long) {
        (false, false) => Ok(LongLockOverride::None),
        (true, false) => Ok(LongLockOverride::OverOneYear),
        (true, true) => Ok(LongLockOverride::OverTenYears),
        (false, true) => {
            Err("--allow-very-long-lock needs --allow-long-lock too (the tiers stack)".into())
        }
    }
}

/// Days since 1970-01-01 for a civil date (Hinnant `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + (d - 1); // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

/// The civil date for a day count since 1970-01-01 (Hinnant
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Unix seconds now (test helpers and the time-trigger countdown).
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A unix instant as `YYYY-MM-DDTHH:MM:SSZ` (UTC).
fn fmt_unix_utc(ts: i64) -> String {
    let days = ts.div_euclid(86400);
    let rem = ts.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// A duration in seconds as the two largest non-zero units ("30 days",
/// "1 day 2 hours", "90 minutes", "45 seconds") — the unlock rule's
/// human form ("unlocks 30 days after it confirms", P4F-1).
fn fmt_duration_h(s: i64) -> String {
    if s <= 0 {
        return "0 seconds".into();
    }
    let days = s / 86_400;
    let hours = (s % 86_400) / 3_600;
    let mins = (s % 3_600) / 60;
    let secs = s % 60;
    let mut parts: Vec<String> = Vec::new();
    for (n, unit) in [
        (days, "day"),
        (hours, "hour"),
        (mins, "minute"),
        (secs, "second"),
    ] {
        if n > 0 {
            parts.push(if n == 1 {
                format!("1 {unit}")
            } else {
                format!("{n} {unit}s")
            });
        }
        if parts.len() == 2 {
            break;
        }
    }
    parts.join(" ")
}

/// Days in a civil month (leap-aware) — validates `--after-time` dates.
fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// The confirmation prompt (card P3-B4-4: "confirm with `--yes` or at a
/// prompt"). Strict-JSON mode writes the prompt to stderr so stdout stays
/// one object; otherwise it goes to stdout. The answer is read from stdin
/// (works piped: `echo y | rl-cli send ...`).
fn ask_confirm(json: bool) -> bool {
    ask_confirm_to("send", json)
}

/// [`ask_confirm`] for an action with its own word (`create`, `mint`).
fn ask_confirm_to(action: &str, json: bool) -> bool {
    let mut line = String::new();
    if json {
        eprint!("confirm {action}? [y/N] ");
        let _ = std::io::stderr().flush();
    } else {
        print!("confirm {action}? [y/N] ");
        let _ = std::io::stdout().flush();
    }
    match std::io::stdin().read_line(&mut line) {
        Ok(n) if n > 0 => answer_confirms(&line),
        _ => false,
    }
}

/// y/yes (any case, trimmed) confirms; everything else — including an
/// empty line — does not. A spend is never confirmed by silence.
fn answer_confirms(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The draft in human mode (card P3-B4-4: "draft, show it, then confirm"):
/// fees, size, both script sides and any warnings, before the prompt.
fn print_draft_human(d: &Draft, params: &Params) {
    println!("draft {}:", d.id.0);
    println!("  miner fee:   {} sat", d.miner_fee_sats);
    if let Some(sf) = d.special_fee_sats {
        println!("  special fee: {sf} sat");
    }
    println!("  size:        {} bytes", d.size_bytes);
    println!("  inputs:");
    for v in &d.inputs {
        println!("    - {}", view_line(v, params));
    }
    println!("  outputs:");
    for v in &d.outputs {
        println!("    - {}", view_line(v, params));
    }
    if !d.warnings.is_empty() {
        println!("  warnings:");
        for w in &d.warnings {
            println!("    - {w}");
        }
    }
}

/// One script view as a line: the address (display form) or a script
/// prefix, the value in sat, an "asset" note when the view carries
/// transfer data (P4-B3-2) and an "(ours)" marker.
fn view_line(v: &ScriptView, params: &Params) -> String {
    let who = match &v.address {
        Some(a) => a.display(params),
        None => format!("script 0x{}", hex_short(&v.script)),
    };
    let val = v
        .value_sats
        .map(|s| format!(" {s} sat"))
        .unwrap_or_default();
    let asset = asset_note(v);
    let ours = if v.is_ours { " (ours)" } else { "" };
    format!("{who}{val}{asset}{ours}")
}

/// The asset annotation for a view carrying transfer data (P4-B3-2): the
/// unique id(s) (a run shows first–last) plus the amount in base units
/// (the view carries no metadata for the decimals).
fn asset_note(v: &ScriptView) -> String {
    let Some(a) = v.asset.as_ref() else {
        return String::new();
    };
    let count = (a.amount / rl_core::amount::COIN_I64).max(1) as u64;
    if a.is_unique {
        match a.unique_id {
            Some(id) if count == 1 => format!("  [unique id {id}]"),
            Some(id) => format!("  [unique ids {id}–{}]", id + count - 1),
            None => format!("  [{} unique ids]", count),
        }
    } else {
        format!("  [{} base units]", a.amount)
    }
}

/// The first 16 bytes of a script as hex (a longer script gets `...`).
fn hex_short(b: &[u8]) -> String {
    let n = b.len().min(16);
    let h: String = b[..n].iter().map(|x| format!("{x:02x}")).collect();
    if b.len() > n { format!("{h}...") } else { h }
}

/// A script's full bytes as hex (JSON).
fn hex_bytes(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The draft as the JSON object both `send` results embed. Asset views
/// (P4-B3-2) carry their transfer data under `asset` (`null` otherwise).
fn draft_json(d: &Draft, params: &Params) -> Value {
    let views = |vs: &[ScriptView]| -> Vec<Value> {
        vs.iter()
            .map(|v| {
                json!({
                    "address": v.address.as_ref().map(|a| a.display(params)),
                    "value_sats": v.value_sats,
                    "is_ours": v.is_ours,
                    "script_hex": hex_bytes(&v.script),
                    "asset": v.asset.as_ref().map(|a| json!({
                        "id": a.asset_id,
                        "is_unique": a.is_unique,
                        "unique_id": a.unique_id,
                        "amount": a.amount,
                    })),
                })
            })
            .collect()
    };
    json!({
        "id": d.id.0,
        "miner_fee_sats": d.miner_fee_sats,
        "special_fee_sats": d.special_fee_sats,
        "size_bytes": d.size_bytes,
        "warnings": d.warnings,
        "inputs": views(&d.inputs),
        "outputs": views(&d.outputs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::BlockHash;
    use rl_core::Txid;
    use rl_core::api::{Balances, DraftId, PeerSummary, SyncProgress};

    /// Fable 015/021: the CLI shares Core's single wallet-name validator —
    /// every refused shape is refused on both sides, every safe name
    /// accepted on both sides (the old CLI mirror counted bytes and let
    /// Windows-hostile names through).
    #[test]
    fn validate_name_delegates_to_core() {
        let mut refused: Vec<String> = vec![
            "".into(),
            "a:b".into(),
            "a<b".into(),
            "a>b".into(),
            "a\"b".into(),
            "a/b".into(),
            "a\\b".into(),
            "a|b".into(),
            "a?b".into(),
            "a*b".into(),
            "con".into(),
            "CON.txt".into(),
            "Com2".into(),
            "lpt9".into(),
            "NUL.bak".into(),
            "aux".into(),
            "prn".into(),
            "x.".into(),
            "x ".into(),
            "a\tb".into(),
            "a\u{7f}b".into(),
            ".hidden".into(),
        ];
        refused.push("a".repeat(65));
        for name in &refused {
            assert!(
                validate_name(name).is_err(),
                "{name:?} must be refused by the CLI"
            );
            assert!(
                rl_core::wallet_name_error(name).is_some(),
                "{name:?} must be refused by Core"
            );
        }
        let mut accepted: Vec<String> = vec![
            "Ünïcödé wallet 1".into(),
            "my-savings_2".into(),
            "COM10".into(), // not COM1–COM9
            "CONX".into(),  // base is not CON
            "null".into(),  // base is not NUL
        ];
        accepted.push("我".repeat(rl_core::MAX_WALLET_NAME_CHARS));
        for name in &accepted {
            assert!(
                validate_name(name).is_ok(),
                "{name:?} must be accepted by the CLI"
            );
            assert!(
                rl_core::wallet_name_error(name).is_none(),
                "{name:?} must be accepted by Core"
            );
        }
    }

    /// P6-X36-R: `balance` with a reward still maturing: the text line and
    /// the JSON keys carry the amount in its own bucket, apart from futures.
    #[test]
    fn balance_shows_a_non_zero_maturing_amount_in_text_and_json() {
        let b = Balances {
            confirmed_sats: 100_000,
            unconfirmed_sats: 7,
            future_locked_sats: 40_000,
            maturing_sats: 60_000,
        };
        assert_eq!(
            balance_text(&b),
            "confirmed:     100000 sat (0.00100000)\n\
             unconfirmed:   7 sat (0.00000007)\n\
             future locked: 40000 sat (0.00040000)\n\
             maturing:      60000 sat (0.00060000; rewards spendable at 101 confirmations)"
        );
        let v = balance_json(&b);
        assert_eq!(v["ok"], true);
        assert_eq!(v["confirmed_sats"], 100_000);
        assert_eq!(v["unconfirmed_sats"], 7);
        assert_eq!(v["future_locked_sats"], 40_000);
        assert_eq!(v["maturing_sats"], 60_000);
        assert_eq!(v["confirmed_rtm"], "0.00100000");
        assert_eq!(v["future_locked_rtm"], "0.00040000");
        assert_eq!(v["maturing_rtm"], "0.00060000");
        assert_eq!(v.as_object().map(serde_json::Map::len), Some(9));
    }

    #[test]
    fn rtm_formats_satoshis_to_eight_decimals() {
        assert_eq!(rtm(0), "0.00000000");
        assert_eq!(rtm(1), "0.00000001");
        assert_eq!(rtm(50_000_000), "0.50000000");
        assert_eq!(rtm(123_456_789), "1.23456789");
        assert_eq!(rtm(200_000_000), "2.00000000");
    }

    /// P4-B3-2: `--amount` parses a plain decimal into base units
    /// (value × 10^8) — the round trip through `asset_amount` at 8
    /// decimals must return the user's string, and overflow/refusals are
    /// typed (the asset's own decimals gate runs in the wallet).
    #[test]
    fn parse_asset_amount_units_to_base() {
        assert_eq!(parse_asset_amount("1").unwrap(), 100_000_000);
        assert_eq!(parse_asset_amount("1.5").unwrap(), 150_000_000);
        assert_eq!(parse_asset_amount("0.00000001").unwrap(), 1);
        assert_eq!(parse_asset_amount(" 3 ").unwrap(), 300_000_000);
        // 4-decimal asset: 1.5 units = 150_000_000 base, exactly.
        assert_eq!(parse_asset_amount("0.0001").unwrap(), 10_000);
        // Refusals.
        assert!(parse_asset_amount("").is_err());
        assert!(parse_asset_amount("-1").is_err());
        assert!(parse_asset_amount("1.2.3").is_err());
        assert!(parse_asset_amount("abc").is_err());
        assert!(parse_asset_amount("0.000000001").is_err()); // 9 places
        assert!(parse_asset_amount("99999999999").is_err()); // > i64/1e8
    }

    /// P6-V30 (finding 068 item 1): `--amount` reads every string like the
    /// GUI's amount boxes (the same table as rl-gui's
    /// `one_amount_rule_for_every_entry_point`), in the CLI's own words.
    /// ".5" is accepted (it was "'.5' is too large").
    #[test]
    fn amount_rule_matches_the_gui() {
        let not_a_number = |s: &str| Err(format!("'{s}' is not a plain decimal number"));
        let rows: [(&str, Result<i64, String>); 13] = [
            ("1", Ok(100_000_000)),
            ("1.", Ok(100_000_000)),
            (".5", Ok(50_000_000)),
            (
                "0.123456789",
                Err("'0.123456789' has more than 8 decimal places".to_owned()),
            ),
            ("1,5", not_a_number("1,5")),
            (" 1 ", Ok(100_000_000)),
            ("1e3", not_a_number("1e3")),
            ("-1", not_a_number("-1")),
            ("+1", not_a_number("+1")),
            ("", Err("amount is empty".to_owned())),
            (".", Err("amount is empty".to_owned())),
            ("92233720368.54775807", Ok(i64::MAX)),
            (
                "92233720368.54775808",
                Err("'92233720368.54775808' is too large".to_owned()),
            ),
        ];
        let wrong: Vec<String> = rows
            .into_iter()
            .filter_map(|(input, want)| {
                let got = parse_asset_amount(input);
                (got != want).then(|| format!("{input:?}: got {got:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `parse_after_time` (P4-B1-2): Unix seconds pass through; ISO-8601
    /// with `Z`/offsets/naive-UTC all land on the same instant; invalid
    /// dates and out-of-range fields refuse.
    #[test]
    fn parse_after_time_unix_and_iso8601() {
        // Unix seconds.
        assert_eq!(parse_after_time("1700000000"), Some(1_700_000_000));
        assert_eq!(parse_after_time(" 1700000000 "), Some(1_700_000_000));
        // ISO-8601 (Z / naive-UTC / space separator agree).
        assert_eq!(
            parse_after_time("2023-11-14T22:13:20Z"),
            Some(1_700_000_000)
        );
        assert_eq!(parse_after_time("2023-11-14 22:13:20"), Some(1_700_000_000));
        assert_eq!(parse_after_time("2023-11-14T22:13:20"), Some(1_700_000_000));
        // Date only = midnight UTC.
        assert_eq!(parse_after_time("2023-11-14"), Some(1_699_920_000));
        // Offsets: 12:00+02:00 is 10:00Z; 12:00-05:00 is 17:00Z.
        assert_eq!(
            parse_after_time("2026-01-01T12:00:00+02:00"),
            parse_after_time("2026-01-01T10:00:00Z")
        );
        assert_eq!(
            parse_after_time("2026-01-01T12:00:00-05:00"),
            parse_after_time("2026-01-01T17:00:00Z")
        );
        // Hour-only offsets.
        assert_eq!(
            parse_after_time("2026-01-01T12:00:00+02"),
            parse_after_time("2026-01-01T10:00:00Z")
        );
        // Fractional seconds are dropped (the trigger is second-granular).
        assert_eq!(
            parse_after_time("2023-11-14T22:13:20.750Z"),
            Some(1_700_000_000)
        );
        // The civil math is anchored: epoch and 2000.
        assert_eq!(parse_after_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_after_time("2000-01-01T00:00:00Z"), Some(946_684_800));
        // Leap day is accepted in a leap year…
        let leap = parse_after_time("2024-02-29T06:30:00Z");
        assert_eq!(leap, parse_after_time("2024-02-29T06:30:00Z"));
        assert!(leap.is_some());
        // …and refused in a non-leap year.
        assert_eq!(parse_after_time("2026-02-29T00:00:00Z"), None);
        // Invalid dates / out-of-range fields.
        assert_eq!(parse_after_time("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_after_time("2026-01-32T00:00:00Z"), None);
        assert_eq!(parse_after_time("2026-01-01T24:00:00Z"), None);
        assert_eq!(parse_after_time("2026-01-01T12:60:00Z"), None);
        assert_eq!(parse_after_time("not-a-time"), None);
        assert_eq!(parse_after_time(""), None);
        assert_eq!(parse_after_time("-5"), None); // negative unix refused
    }

    /// `fmt_unix_utc` round-trips `parse_after_time` and handles
    /// pre-epoch instants (Euclidean day split).
    #[test]
    fn fmt_unix_utc_round_trips() {
        let ts = 1_700_000_000i64;
        let s = fmt_unix_utc(ts);
        assert_eq!(s, "2023-11-14T22:13:20Z");
        assert_eq!(parse_after_time(&s), Some(ts));
        assert_eq!(fmt_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(fmt_unix_utc(946_684_800), "2000-01-01T00:00:00Z");
        assert_eq!(fmt_unix_utc(-86_400), "1969-12-31T00:00:00Z");
    }

    /// `after_time_to_lock` (P4F-1, finding 001): an instant becomes a
    /// DURATION against a fixed `now`; instants in the past and durations
    /// beyond i32 are refused. (Today this conversion did not exist — the
    /// instant went straight into Core's relative `lockTime`.)
    #[test]
    fn after_time_is_converted_to_a_duration() {
        let now = 1_700_000_000i64; // 2023-11-14T22:13:20Z
        // ISO instant 3600 s ahead → duration 3600 (±0 — pure function).
        assert_eq!(after_time_to_lock(&fmt_unix_utc(now + 3600), now), Ok(3600));
        // Unix seconds go through the same conversion.
        assert_eq!(after_time_to_lock(&(now + 7200).to_string(), now), Ok(7200));
        // Exactly `now` → duration 0 → "in the past" (refused too).
        let e = after_time_to_lock(&fmt_unix_utc(now), now).unwrap_err();
        assert!(e.contains("in the past"), "{e}");
        // A yesterday-ish instant is a usage error.
        let e = after_time_to_lock("2023-11-14", now).unwrap_err();
        assert!(e.contains("in the past"), "{e}");
        // Unparseable stays a usage error.
        assert!(after_time_to_lock("nope", now).is_err());
        // A duration beyond i32::MAX (≈ 68 years) is refused.
        let far = now + i32::MAX as i64 + 1;
        let e = after_time_to_lock(&fmt_unix_utc(far), now).unwrap_err();
        assert!(e.contains("i32"), "{e}");
    }

    /// The long-lock flag pair (P4F-1): `--allow-long-lock` =
    /// `OverOneYear`, both flags = `OverTenYears`, `--allow-very-long-lock`
    /// alone is a usage error (the tiers stack).
    #[test]
    fn long_lock_flags_stack() {
        assert_eq!(resolve_long_lock(false, false), Ok(LongLockOverride::None));
        assert_eq!(
            resolve_long_lock(true, false),
            Ok(LongLockOverride::OverOneYear)
        );
        assert_eq!(
            resolve_long_lock(true, true),
            Ok(LongLockOverride::OverTenYears)
        );
        let e = resolve_long_lock(false, true).unwrap_err();
        assert!(e.contains("--allow-long-lock"), "{e}");
    }

    /// `--after-blocks` above i32::MAX is a CLAP usage error (finding 003):
    /// the old `as i32` cast wrapped 2^31 to i32::MIN — a negative trigger
    /// Core silently disables. i32::MAX itself still parses.
    #[test]
    fn after_blocks_above_i32_max_is_a_usage_error() {
        fn parse(args: &[&str]) -> Result<Option<u32>, clap::Error> {
            let cli = Cli::try_parse_from(std::iter::once("rl-cli").chain(args.iter().copied()))?;
            match &cli.cmd {
                Cmd::Future(f) => match &f.kind {
                    FutureKind::Send(a) => Ok(a.after_blocks),
                    _ => panic!("not a future send"),
                },
                _ => panic!("not a future command"),
            }
        }
        let base = ["future", "send", "--to", "Rt1", "--amount", "1"];
        // 2^31 wraps negative → refused at parse time.
        let mut args: Vec<&str> = base.to_vec();
        args.extend_from_slice(&["--after-blocks", "2147483648"]);
        let e = parse(&args).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ValueValidation), "{e:?}");
        // ...and i32::MAX itself parses (the trigger's own maximum).
        let mut args: Vec<&str> = base.to_vec();
        args.extend_from_slice(&["--after-blocks", "2147483647"]);
        let a = parse(&args).unwrap();
        assert_eq!(a, Some(i32::MAX as u32));
    }

    /// P6-X63a: `import` takes `--fast` and `--electrum` as `restore` does,
    /// and both commands pick their servers through the one helper: the
    /// curated list by default, the `--electrum` list when given, nothing
    /// without `--fast`.
    #[test]
    fn import_fast_takes_the_servers_restore_fast_takes() {
        fn parse(args: &[&str]) -> (bool, Vec<String>) {
            let cli = Cli::try_parse_from(std::iter::once("rl-cli").chain(args.iter().copied()))
                .expect("the command line parses");
            match cli.cmd {
                Cmd::Import(a) => (a.fast, a.electrum),
                Cmd::Restore(a) => (a.fast, a.electrum),
                _ => panic!("not import or restore"),
            }
        }
        let own = vec!["a.example:50002".to_string(), "b.example:50001".to_string()];
        let curated: Vec<String> = CURATED_ELECTRUM_SERVERS
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!curated.is_empty(), "the curated list is set");

        let (fast, servers) = parse(&["import", "--fast", "w.txt"]);
        assert!(fast);
        assert_eq!(fast_electrum_servers(fast, &servers), curated);
        let (fast, servers) = parse(&[
            "import",
            "--fast",
            "--electrum",
            "a.example:50002,b.example:50001",
            "w.txt",
        ]);
        assert!(fast);
        assert_eq!(servers, own);
        assert_eq!(fast_electrum_servers(fast, &servers), own);
        // `--electrum` without `--fast` turns nothing on (as for restore).
        let (fast, servers) = parse(&["import", "--electrum", "a.example:50002", "w.txt"]);
        assert!(!fast);
        assert!(fast_electrum_servers(fast, &servers).is_empty());
        let (fast, servers) = parse(&["import", "w.txt"]);
        assert!(!fast && servers.is_empty());

        // The same lines on `restore` give the same servers.
        let (fast, servers) = parse(&["restore", "--fast", "--xpub", "x"]);
        assert_eq!(fast_electrum_servers(fast, &servers), curated);
        let (fast, servers) = parse(&[
            "restore",
            "--fast",
            "--electrum",
            "a.example:50002,b.example:50001",
            "--xpub",
            "x",
        ]);
        assert_eq!(fast_electrum_servers(fast, &servers), own);

        // A bad server entry is a usage error on `import` too.
        let e = Cli::try_parse_from(["rl-cli", "import", "--fast", "--electrum", "nope", "w.txt"])
            .err()
            .expect("a server without a port is refused");
        assert!(matches!(e.kind(), ErrorKind::ValueValidation), "{e:?}");
    }

    /// P7-W2: `--wallet-dat` is one of restore's source flags — the clap
    /// source group excludes every other source (`--file`, `--wif`, ...),
    /// and a bare `--wallet-dat` parses to the file's path.
    #[test]
    fn restore_wallet_dat_excludes_the_other_sources() {
        for other in [
            &["--file", "d.txt"],
            &["--wif-file", "w.txt"],
            &["--wif", "cVx..."],
            &["--words-file", "m.txt"],
            &["--words", "abandon about"],
            &["--xpub", "xpub..."],
        ] {
            let args = std::iter::once("rl-cli")
                .chain(std::iter::once("restore"))
                .chain(other.iter().copied())
                .chain(["--wallet-dat", "wallet.dat"]);
            let e = Cli::try_parse_from(args)
                .err()
                .unwrap_or_else(|| panic!("{} + --wallet-dat must be refused", other[0]));
            assert!(
                matches!(e.kind(), ErrorKind::ArgumentConflict),
                "{} + --wallet-dat should be an argument conflict, got {e:?}",
                other[0]
            );
        }
        // A bare `--wallet-dat` parses; the path rides through as an OsStr
        // (a PathBuf, never parsed as text).
        let cli = Cli::try_parse_from(["rl-cli", "restore", "--wallet-dat", "wallet.dat"]).unwrap();
        match cli.cmd {
            Cmd::Restore(a) => assert_eq!(a.wallet_dat.as_deref(), Some(Path::new("wallet.dat"))),
            _ => panic!("not restore"),
        }
    }

    /// P7-W2: the `restore` help line for `--wallet-dat` names the source
    /// and carries the one-wallet warning (the same sentence the result's
    /// `warnings` always carries for this source).
    #[test]
    fn restore_help_lists_the_wallet_dat_source_and_its_warning() {
        let e = Cli::try_parse_from(["rl-cli", "restore", "--help"])
            .err()
            .expect("--help is a display error");
        assert!(matches!(e.kind(), ErrorKind::DisplayHelp), "{e:?}");
        let help = e.to_string();
        assert!(
            help.contains("--wallet-dat <PATH>"),
            "the flag is listed:\n{help}"
        );
        assert!(
            help.contains(WALLET_DAT_ONE_WALLET_WARNING),
            "the one-wallet warning is in the help:\n{help}"
        );
        // The password file's flag is listed too (the same pattern as the
        // vault's --password-file).
        assert!(help.contains("--wallet-dat-password-file"), "{help}");
    }

    /// P7-W2: the JSON result keeps the `--file` shape for the dat source
    /// — one renderer for every source; the dat restore adds no fields of
    /// its own, only its one-wallet warning in `warnings`.
    #[test]
    fn restore_result_json_keeps_the_file_shape_for_the_dat_source() {
        let info = WalletInfo {
            name: "w1c".to_string(),
            created_at: 0,
            words: None,
            xpub: Some("xpubregtest".to_string()),
            warnings: vec![WALLET_DAT_ONE_WALLET_WARNING.to_string()],
        };
        let v = wallet_result_json(&info);
        assert_eq!(v["ok"], true);
        assert_eq!(v["name"], "w1c");
        assert_eq!(v["created_at"], 0);
        assert!(v["mnemonic"].is_null(), "restore never re-shows words");
        assert_eq!(v["xpub"], "xpubregtest");
        assert_eq!(v["warnings"][0], WALLET_DAT_ONE_WALLET_WARNING);
        // Exactly these keys — nothing per-source.
        let keys: std::collections::BTreeSet<_> =
            v.as_object().expect("object").keys().cloned().collect();
        assert_eq!(
            keys,
            ["created_at", "mnemonic", "name", "ok", "warnings", "xpub"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

    /// `fmt_duration_h` humanizes the unlock-rule duration (P4F-1): the
    /// two largest non-zero units.
    #[test]
    fn duration_human_form() {
        assert_eq!(fmt_duration_h(0), "0 seconds");
        assert_eq!(fmt_duration_h(45), "45 seconds");
        assert_eq!(fmt_duration_h(90), "1 minute 30 seconds");
        assert_eq!(fmt_duration_h(5940), "1 hour 39 minutes");
        assert_eq!(fmt_duration_h(86_400), "1 day");
        assert_eq!(fmt_duration_h(30 * 86_400), "30 days");
        assert_eq!(fmt_duration_h(86_400 + 7200), "1 day 2 hours");
    }

    /// The Hinnant civil-date walk round-trips over 40 years from the
    /// epoch — the calendar behind `--after-time` and the countdown.
    #[test]
    fn civil_days_round_trip_over_forty_years() {
        for d in 0..=40 * 366 {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m as i64, dd as i64), d);
        }
    }

    /// `asset_amount` follows Core's display scale (value = base/1e8 with
    /// `decimals` digits after the point); unknown decimals render raw base.
    #[test]
    fn asset_amount_scales_to_the_assets_decimals() {
        // decimals=4: value = base/1e8 with 4 digits (25.5 → "25.5000").
        assert_eq!(asset_amount(2_550_000_000, Some(4)), "25.5000");
        assert_eq!(asset_amount(10_000_000_000, Some(4)), "100.0000");
        // decimals=2 (the NFT default): 1e10 base = 100 whole.
        assert_eq!(asset_amount(10_000_000_000, Some(2)), "100.00");
        // decimals=0: whole coins only.
        assert_eq!(asset_amount(10_000_000_000, Some(0)), "100");
        // Unknown decimals (None) → raw base integer (0 stays "0").
        assert_eq!(asset_amount(2_550_000_000, None), "2550000000");
        assert_eq!(asset_amount(0, None), "0");
        // Zero at known decimals keeps the decimal width.
        assert_eq!(asset_amount(0, Some(4)), "0.0000");
        // A sub-whole amount at 4 decimals (0.0001 = 10^4 base).
        assert_eq!(asset_amount(10_000, Some(4)), "0.0001");
    }

    /// `format_ranges` renders flat `[start,end,…]` pairs (end exclusive) as
    /// inclusive `start-last`; a lone id is just the id; empty pairs drop.
    #[test]
    fn format_ranges_renders_inclusive_pairs() {
        assert_eq!(format_ranges(&[0, 100]), "0-99");
        assert_eq!(format_ranges(&[0, 1]), "0");
        assert_eq!(format_ranges(&[0, 100, 250, 300]), "0-99, 250-299");
        assert_eq!(format_ranges(&[]), "");
        // A zero-length pair (start == end) contributes nothing.
        assert_eq!(format_ranges(&[7, 7]), "");
    }

    #[test]
    fn phase_names_cover_all_sync_phases() {
        assert_eq!(phase_name(SyncPhase::Idle), "idle");
        assert_eq!(phase_name(SyncPhase::Headers), "headers");
        assert_eq!(phase_name(SyncPhase::Scanning), "scanning");
        assert_eq!(phase_name(SyncPhase::SteadyState), "steady_state");
    }

    /// Fable 016 (D3): `--birthday YYYY-MM` carries the GUI month picker's
    /// meaning — the midnight of the day before that month's first day.
    #[test]
    fn birthday_month_is_midnight_before_that_month() {
        // 2021-03 → 2021-02-28T00:00Z (2021's February ends on the 28th).
        assert_eq!(parse_birthday_month("2021-03"), Some(1_614_470_400));
        // 2021-01 → 2020-12-31T00:00Z (crosses the year boundary).
        assert_eq!(parse_birthday_month("2021-01"), Some(1_609_372_800));
        // 2020-03 → 2020-02-29T00:00Z (leap-year February has 29 days).
        assert_eq!(parse_birthday_month("2020-03"), Some(1_582_934_400));
        // A normal 30-day month: 2021-04 → 2021-03-31T00:00Z.
        assert_eq!(parse_birthday_month("2021-04"), Some(1_617_148_800));
    }

    #[test]
    fn birthday_month_rejects_bad_input() {
        for bad in [
            "2021",      // no month
            "2021-13",   // month out of range
            "2021-0",    // month zero
            "2021-1x",   // garbage month
            "21-03",     // two-digit year
            "abc",       // not a date
            "2021-03-x", // trailing junk
            "1969-12",   // before unix time
            "-2021-03",  // negative year
        ] {
            assert_eq!(parse_birthday_month(bad), None, "{bad:?} must reject");
        }
    }

    /// P6-BADGE-2 item 4: the history status word — the same words the GUI
    /// reads (it mirrors `rl_gui::vm::format::status_badge`). Unmined →
    /// "unconfirmed 0/6"; under six blocks → "unconfirmed n/6"; six deep, a
    /// ChainLock (Final), or an InstantSend-locked payment once in a block →
    /// "confirmed" (a locked-but-unmined payment stays "unconfirmed 0/6" —
    /// the lock is the JSON's `instant_locked` / the "(instantsend)" note);
    /// Unverified/Conflicted/Dropped keep their words; no usable tip → the
    /// bare "unconfirmed".
    #[test]
    fn status_word_matches_the_gui_words() {
        let tip = Some(104u32);
        // Not in a block.
        assert_eq!(
            status_word(TxStatus::Confirmed, None, tip, false),
            "unconfirmed 0/6"
        );
        // Mined, five of six blocks (h100 under tip 104: 104−100+1).
        assert_eq!(
            status_word(TxStatus::Confirmed, Some(100), tip, false),
            "unconfirmed 5/6"
        );
        // Six blocks (h99 under tip 104 is already 6: 104−99+1; h98 → 7).
        assert_eq!(
            status_word(TxStatus::Confirmed, Some(98), tip, false),
            "confirmed"
        );
        // A ChainLock (Final): confirmed from its first block, no count.
        assert_eq!(
            status_word(TxStatus::Final, Some(99), tip, false),
            "confirmed"
        );
        // An InstantSend lock: unmined the word stays "unconfirmed 0/6"
        // (the lock rides the instant_locked field / the "(instantsend)"
        // note); once in a block the lock is enough for "confirmed".
        assert_eq!(
            status_word(TxStatus::Instant, None, tip, false),
            "unconfirmed 0/6"
        );
        assert_eq!(
            status_word(TxStatus::Instant, Some(99), tip, false),
            "confirmed"
        );
        // The `instant_locked` fact drives the same (a mined Confirmed row).
        assert_eq!(
            status_word(TxStatus::Confirmed, Some(99), tip, true),
            "confirmed"
        );
        // Locked but not yet mined: still "unconfirmed 0/6".
        assert_eq!(
            status_word(TxStatus::Confirmed, None, tip, true),
            "unconfirmed 0/6"
        );
        // The other states keep their words.
        assert_eq!(
            status_word(TxStatus::Unverified, None, tip, false),
            "unverified"
        );
        assert_eq!(
            status_word(TxStatus::Conflicted, Some(99), tip, false),
            "conflicted"
        );
        assert_eq!(
            status_word(TxStatus::Dropped, Some(99), tip, false),
            "dropped"
        );
        // No usable tip (None, or stale below the height): the bare word.
        assert_eq!(
            status_word(TxStatus::Confirmed, Some(99), None, false),
            "unconfirmed"
        );
        assert_eq!(
            status_word(TxStatus::Confirmed, Some(110), Some(104), false),
            "unconfirmed"
        );
    }

    #[test]
    fn only_y_or_yes_confirms() {
        for ok in ["y", "Y", "yes", "YES", "  y  "] {
            assert!(answer_confirms(ok), "{ok:?} must confirm");
        }
        for no in ["n", "no", "", " ", "yep", "confirmed", "yes please"] {
            assert!(!answer_confirms(no), "{no:?} must not confirm");
        }
    }

    #[test]
    fn view_line_renders_script_prefix_without_address() {
        let v = ScriptView {
            script: vec![0x04, 0x11, 0x22, 0x33],
            address: None,
            value_sats: Some(1234),
            is_ours: true,
            asset: None,
        };
        assert_eq!(
            view_line(&v, &Params::for_chain(Chain::Regtest)),
            "script 0x04112233 1234 sat (ours)"
        );
    }

    #[test]
    fn draft_json_shape_is_stable() {
        let d = Draft {
            id: DraftId(7),
            inputs: vec![],
            outputs: vec![ScriptView {
                script: vec![0x76, 0xa9],
                address: None,
                value_sats: Some(5_000_000),
                is_ours: false,
                asset: None,
            }],
            miner_fee_sats: 226,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: vec!["dust output".to_string()],
            change_index: None,
            asset_change_index: None,
        };
        let v = draft_json(&d, &Params::for_chain(Chain::Mainnet));
        assert_eq!(v["id"], 7);
        assert_eq!(v["miner_fee_sats"], 226);
        assert_eq!(v["special_fee_sats"], Value::Null);
        assert_eq!(v["outputs"][0]["value_sats"], 5_000_000);
        assert_eq!(v["outputs"][0]["script_hex"], "76a9");
        assert_eq!(v["inputs"].as_array().map(|a| a.len()), Some(0));
        assert_eq!(v["warnings"][0], "dust output");
    }

    #[test]
    fn sync_json_reports_phase_tip_and_eta() {
        let snap = Snapshot {
            balances: Balances::default(),
            sync: SyncProgress {
                phase: SyncPhase::Headers,
                height: 10,
                target_height: 100,
                peers: 3,
                eta_secs: Some(60),
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            },
            tip_height: 10,
            tip_hash: BlockHash::ZERO,
            tip_chainlocked: false,
            peers: PeerSummary {
                connected: 3,
                limit: 8,
                distinct_subnets: 2,
            },
        };
        let v = sync_json(false, &snap, 0, None, Some(true));
        assert_eq!(v["synced"], false);
        assert_eq!(v["phase"], "headers");
        assert_eq!(v["height"], 10);
        assert_eq!(v["target_height"], 100);
        assert_eq!(v["eta_secs"], 60);
        assert_eq!(
            v["tip_hash"],
            "0000000000000000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(v["tip_chainlocked"], false);
        assert_eq!(v["assets_resolved"], 0);
        // Fable 028a (P5-FX-028a): the new fields — a clean phase reports
        // no error (null), an agreed tip, and the scan height.
        assert_eq!(v["scanned_height"], 10);
        assert_eq!(v["tip_agreed"], true);
        assert!(v["phase_error"].is_null());
    }

    /// Fable 028a (P5-FX-028a): on an exit-5 shape (not synced yet) the
    /// object still carries the last phase error, the phase reached, the
    /// header tip and the agreement flag — the fields the polling loop in
    /// `tools/suites/mainnet-spend.sh` fails fast on.
    #[test]
    fn sync_json_exit5_shape_carries_the_phase_error() {
        let snap = Snapshot {
            balances: Balances::default(),
            sync: SyncProgress {
                phase: SyncPhase::Scanning,
                height: 42,
                target_height: 100,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            },
            tip_height: 100,
            tip_hash: BlockHash::ZERO,
            tip_chainlocked: false,
            peers: PeerSummary {
                connected: 3,
                limit: 8,
                distinct_subnets: 2,
            },
        };
        let v = sync_json(
            false,
            &snap,
            0,
            Some("SML: quorum made no progress"),
            Some(false),
        );
        assert_eq!(v["synced"], false);
        assert_eq!(v["phase"], "scanning");
        assert_eq!(v["tip_height"], 100);
        assert_eq!(v["scanned_height"], 42);
        assert_eq!(v["tip_agreed"], false);
        assert_eq!(v["phase_error"], "SML: quorum made no progress");
        // No `Tip` seen yet (a timeout during the header phases): null —
        // the CLI reports what it saw, never a guess (P5-FX-028a-F1).
        assert!(sync_json(false, &snap, 0, None, None)["tip_agreed"].is_null());
    }

    /// Fable 028a: the capture layer records the last warn-or-above
    /// message (the failed startup phase line) into the slot `sync --json`
    /// reads; a later warning replaces it, and `take_last_warn` empties
    /// the slot so a later command cannot inherit a stale error.
    #[test]
    fn warn_capture_records_the_last_phase_error() {
        let sub = tracing_subscriber::registry().with(WarnCapture);
        let _guard = tracing::subscriber::set_default(sub);
        // Clear anything an earlier test left behind.
        take_last_warn();
        tracing::warn!("live driver: startup: SML: quorum made no progress (retrying in 5 s)");
        assert_eq!(
            take_last_warn().as_deref(),
            Some("live driver: startup: SML: quorum made no progress (retrying in 5 s)")
        );
        // A later error replaces the earlier one; take empties the slot.
        tracing::error!("sporks: fetch failed");
        assert_eq!(take_last_warn().as_deref(), Some("sporks: fetch failed"));
        assert!(take_last_warn().is_none());
    }

    /// P6-V18: the 2FA and sending-window refusals exit 2 (vault); a
    /// changed wallet file stays a store error (3).
    #[test]
    fn second_factor_refusals_exit_as_vault_errors() {
        for e in [
            CoreError::SecondFactorRequired,
            CoreError::SecondFactorWrong,
            CoreError::SecondFactorWait { seconds: 30 },
            CoreError::ClockOff,
            CoreError::SpendingWindowClosed,
        ] {
            assert_eq!(v1_exit_code(&e), EXIT_VAULT, "{e:?}");
        }
        assert_eq!(v1_exit_code(&CoreError::WalletFileChanged), EXIT_STORE);
    }

    /// P6-V18: the refusals in plain words — where a code comes from, how
    /// long to wait, the clock, the changed file — and a window that
    /// closed during a slow confirm says to run the command again.
    #[test]
    fn second_factor_messages_are_plain_words() {
        let m = unlock_error_message(&CoreError::SecondFactorRequired);
        assert!(m.contains("--code") && m.contains("RL_2FA_CODE"), "{m}");
        let m = unlock_error_message(&CoreError::SecondFactorWait { seconds: 42 });
        assert!(m.contains("Wait 42 seconds"), "{m}");
        let m = unlock_error_message(&CoreError::SecondFactorWrong);
        assert!(m.contains("not right"), "{m}");
        let m = unlock_error_message(&CoreError::ClockOff);
        assert!(m.contains("date and time"), "{m}");
        let m = unlock_error_message(&CoreError::WalletFileChanged);
        assert!(m.contains("changed outside Raptor Lite"), "{m}");
        let m = confirm_error_message(&CoreError::SpendingWindowClosed);
        assert!(
            m.contains("run the command again") && m.contains("nothing was sent"),
            "{m}"
        );
        // Every other confirm error keeps Core's text.
        assert_eq!(
            confirm_error_message(&CoreError::WrongPassword),
            CoreError::WrongPassword.to_string()
        );
    }

    /// P6-X28 (the owner, 11-25, Q1 = A): a broadcast reject says two network
    /// peers refused it, nothing was recorded and the user can send again —
    /// never "may still go through" — and `--help` tells a script that a
    /// send exiting 3 with "broadcast rejected" is not retried blindly.
    #[test]
    fn a_broadcast_reject_says_two_peers_refused_it_and_help_warns_scripts() {
        let m = confirm_error_message(&CoreError::BroadcastRejected {
            reason: "tx: bad-txns".into(),
            fee: false,
        });
        assert_eq!(
            m,
            "broadcast rejected: two network peers refused it (tx: bad-txns). Nothing was \
             recorded; you can send again"
        );
        assert!(!m.contains("may still go through"), "{m}");
        assert!(
            EXIT_CODES_EPILOGUE.contains("exits 3 with \"broadcast rejected\"")
                && EXIT_CODES_EPILOGUE.contains("never retry it blindly"),
            "{EXIT_CODES_EPILOGUE}"
        );
    }

    /// P6-X51 (X38-R C3): the `--help` exit-codes list fits an 80-column
    /// terminal, so no line wraps and breaks the list's indent. Red: the
    /// 86-character exit-2 line.
    #[test]
    fn the_exit_codes_list_fits_80_columns() {
        for line in EXIT_CODES_EPILOGUE.lines() {
            assert!(
                line.chars().count() <= 80,
                "{} columns: {line}",
                line.chars().count()
            );
        }
        assert!(
            EXIT_CODES_EPILOGUE.contains(
                "  2  vault / wrong password / Two-Factor Authentication (2FA) code / closed\n     \
                 sending window (at restore-backup, a wrong password and a backup\n     \
                 damaged in its header look the same)\n"
            ),
            "{EXIT_CODES_EPILOGUE}"
        );
        // P6-X12c3e: exit 1 names a backup --out inside the data folder, and
        // a send that may still go through tells a script to check history.
        assert!(
            EXIT_CODES_EPILOGUE.contains(
                "  1  usage error (bad arguments, missing input, a backup --out inside the\n     \
                 data folder, a new password the rule refuses)\n"
            ),
            "{EXIT_CODES_EPILOGUE}"
        );
        assert!(
            EXIT_CODES_EPILOGUE.ends_with(
                "\n\nA send that exits 3 with \"may still go through\" kept its payment:\n\
                 check history first."
            ),
            "{EXIT_CODES_EPILOGUE}"
        );
    }

    /// P6-V18: `--code` is trimmed and wins over everything else.
    #[test]
    fn second_factor_code_takes_the_flag_first() {
        let c = second_factor_code(Some(" 123456\n")).unwrap();
        assert_eq!(c.as_str(), "123456");
    }

    #[test]
    fn v1_exit_codes_map_vault_and_store() {
        assert_eq!(v1_exit_code(&CoreError::WrongPassword), EXIT_VAULT);
        assert_eq!(v1_exit_code(&CoreError::WalletLocked), EXIT_VAULT);
        assert_eq!(v1_exit_code(&CoreError::NoWallet), EXIT_STORE);
        assert_eq!(
            v1_exit_code(&CoreError::InsufficientFunds {
                required_sats: 1,
                available_sats: 0
            }),
            EXIT_STORE
        );
        assert_eq!(
            v1_exit_code(&CoreError::BroadcastRejected {
                reason: "x".into(),
                fee: false,
            }),
            EXIT_STORE
        );
        assert_eq!(v1_exit_code(&CoreError::Io("disk".into())), EXIT_STORE);
        assert_eq!(v1_exit_code(&CoreError::Other("misc".into())), EXIT_STORE);
    }

    /// P6-X09 (finding 209): a refused new password is a usage error for
    /// create (`importing` false) and restore/import (`importing` true);
    /// the backup refusals map to the closest existing codes.
    #[test]
    fn x09_weak_password_and_backup_exit_codes() {
        use rl_core::api::PasswordProblem;
        for importing in [false, true] {
            for p in [PasswordProblem::TooShort, PasswordProblem::Common] {
                let e = CoreError::WeakPassword(p);
                assert_eq!(core_exit_code(&e, importing), EXIT_USAGE, "{e:?}");
            }
        }
        for e in [
            CoreError::BackupDamaged,
            CoreError::BackupOldFormat,
            CoreError::BackupTooNew,
        ] {
            assert_eq!(backup_exit_code(&e), EXIT_IMPORT, "{e:?}");
        }
        for e in [
            CoreError::WrongPassword,
            CoreError::SecondFactorRequired,
            CoreError::SecondFactorWrong,
            CoreError::SecondFactorWait { seconds: 30 },
        ] {
            assert_eq!(backup_exit_code(&e), EXIT_VAULT, "{e:?}");
        }
        for e in [
            CoreError::BackupFileExists,
            CoreError::WalletAlreadyHere,
            CoreError::NoWallet,
            CoreError::Io("could not read the backup file".into()),
        ] {
            assert_eq!(backup_exit_code(&e), EXIT_STORE, "{e:?}");
        }
        // P6-X29 (delta a3 F1): a target in the data directory is usage (1).
        assert_eq!(backup_exit_code(&CoreError::BackupInDataFolder), EXIT_USAGE);
        assert!(BACKUP_WRONG_PASSWORD.contains("damaged"));
    }

    /// P4-B4-2: `services set <name> <value>` parsing — typos are usage
    /// errors before any runtime starts; `ask` is ipfs-previews-only.
    #[test]
    fn services_set_values_parse_and_reject_typos() {
        assert_eq!(
            parse_service_value("fiat-price", "on"),
            Ok(ServiceTarget::FiatPrice(true))
        );
        assert_eq!(
            parse_service_value("fiat-price", "off"),
            Ok(ServiceTarget::FiatPrice(false))
        );
        assert_eq!(
            parse_service_value("update-check", "on"),
            Ok(ServiceTarget::UpdateCheck(true))
        );
        assert_eq!(
            parse_service_value("ipfs-previews", "ask"),
            Ok(ServiceTarget::IpfsPreviews(IpfsPreviews::Ask))
        );
        assert_eq!(
            parse_service_value("ipfs-previews", "on"),
            Ok(ServiceTarget::IpfsPreviews(IpfsPreviews::On))
        );
        assert_eq!(
            parse_service_value("ipfs-previews", "off"),
            Ok(ServiceTarget::IpfsPreviews(IpfsPreviews::Off))
        );
        assert!(parse_service_value("fiat-price", "ask").is_err());
        assert!(parse_service_value("fiat-price", "ASK").is_err());
        assert!(parse_service_value("price", "on").is_err());
        assert_eq!(
            parse_service_value("ipfs-previews", "nope"),
            Err("unknown value \"nope\" for ipfs-previews (on|off|ask)".to_string())
        );
        // apply/shown round trip
        let mut s = ServicesSettings::default();
        assert_eq!(s.ipfs_previews, IpfsPreviews::Ask);
        ServiceTarget::IpfsPreviews(IpfsPreviews::On).apply(&mut s);
        assert_eq!(s.ipfs_previews, IpfsPreviews::On);
        assert_eq!(ServiceTarget::FiatPrice(false).shown(), "off");
    }

    /// `lock_countdown` (P4-B1-F3) runs the ledger's block trigger
    /// `(tip + 1) − h ≥ m` in reverse: `blocks_left = (h + m) − (tip + 1)`.
    /// A coin confirmed at `h = 10` with `maturity = 3` matures at
    /// `tip = 12` (`(12 + 1) − 10 ≥ 3`); one block earlier (`tip = 11`)
    /// the ledger still locks it and the countdown says 1. The pre-F3
    /// formula `h + m − tip` would have said 2 at `tip = 11` and 1 on the
    /// maturity block itself — one block high the whole way down.
    #[test]
    fn lock_countdown_counts_down_to_the_ledger_maturity_block() {
        let lock = FutureLock {
            txid: Txid::ZERO,
            amount_sats: 1_000_000_000,
            maturity: Some(3),
            lock_time: None,
            confirmed_height: Some(10),
            confirmed_time: Some(1_700_000_000),
            spendable: false,
            direction: FutureDirection::Incoming,
            recipient: None,
        };
        // One block before maturity: (10 + 3) − (11 + 1) = 1.
        assert_eq!(lock_countdown(&lock, 11, 0), json!({"blocks_left": 1}));
        // Three blocks before: 13 − (9 + 1) = 3.
        assert_eq!(lock_countdown(&lock, 9, 0), json!({"blocks_left": 3}));
        // On the maturity block the ledger has unlocked the coin, so the
        // countdown is null — and the formula saturates at 0 below it.
        let matured = FutureLock {
            spendable: true,
            ..lock.clone()
        };
        assert_eq!(lock_countdown(&matured, 12, 0), Value::Null);
        assert_eq!(lock_countdown(&lock, 12, 0), json!({"blocks_left": 0}));
        assert_eq!(lock_countdown(&lock, 30, 0), json!({"blocks_left": 0}));

        // `seconds_left` counts the same way on the time axis:
        // `confirmed_time + lock_time − now`, saturating at 0.
        let timed = FutureLock {
            txid: Txid::ZERO,
            amount_sats: 1_000_000_000,
            maturity: None,
            lock_time: Some(600),
            confirmed_height: Some(10),
            confirmed_time: Some(1_700_000_000),
            spendable: false,
            direction: FutureDirection::Incoming,
            recipient: None,
        };
        assert_eq!(
            lock_countdown(&timed, 12, 1_700_000_100),
            json!({"seconds_left": 500})
        );
        assert_eq!(
            lock_countdown(&timed, 12, 1_700_000_700),
            json!({"seconds_left": 0})
        );
    }

    /// P6-V31: only a refusal sentence is printed from the event stream;
    /// other warning texts keep their own paths.
    #[test]
    fn cert_refusal_line_picks_the_refusal_sentence() {
        use rl_core::api::{CoreWarning, Event};
        let refused = rl_core::electrum_pins::CertRefused::Changed {
            server: "x1.raptoreum.com:50002".to_string(),
            pinned: "a".repeat(64),
            seen: "b".repeat(64),
        };
        let sentence = rl_core::electrum_pins::refusal_sentence(&refused);
        let ev = Event::Warning(CoreWarning::Message(sentence.clone()));
        assert_eq!(cert_refusal_line(&ev), Some(sentence.as_str()));
        assert!(sentence.starts_with("The certificate of x1.raptoreum.com:50002 changed"));
        let other = Event::Warning(CoreWarning::Message(
            "electrum fast restore: completeness not cross-checked".to_string(),
        ));
        assert_eq!(cert_refusal_line(&other), None);
        assert_eq!(
            cert_refusal_line(&Event::Warning(CoreWarning::LowPeers(1))),
            None
        );
    }

    /// P6-F002-F1: the warning texts queued since the subscription come
    /// back in order; other events (here a `LowPeers` warning) are skipped
    /// and a drained receiver gives nothing more.
    #[test]
    fn drain_warning_messages_keeps_only_warning_texts() {
        use rl_core::api::{CoreWarning, Event};
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        tx.send(Event::Warning(CoreWarning::LowPeers(1))).unwrap();
        tx.send(Event::Warning(CoreWarning::Message(
            "Sent — waiting for the network to confirm it".to_string(),
        )))
        .unwrap();
        tx.send(Event::Warning(CoreWarning::Message("second".to_string())))
            .unwrap();
        assert_eq!(
            drain_warning_messages(&mut rx),
            vec![
                "Sent — waiting for the network to confirm it".to_string(),
                "second".to_string()
            ]
        );
        assert!(drain_warning_messages(&mut rx).is_empty(), "drained");
    }

    /// P6-F005 (finding 005): the miner-fee sanity bound — a draft above
    /// 1 RTM is refused unless the command carries `--allow-high-fee`;
    /// the bound itself (100 000 000 sat) passes.
    #[test]
    fn miner_fee_sanity_bound_uses_the_allow_high_fee_override() {
        let draft = |miner_fee: u64| Draft {
            id: DraftId(1),
            inputs: vec![],
            outputs: vec![],
            miner_fee_sats: miner_fee,
            special_fee_sats: None,
            size_bytes: 0,
            warnings: vec![],
            change_index: None,
            asset_change_index: None,
        };

        // 1.5 RTM without the flag: refused, naming the bound and the
        // flag that lifts it.
        let e = check_miner_fee(&draft(150_000_000), false).unwrap_err();
        assert!(e.contains("150000000"), "{e}");
        assert!(e.contains("100000000"), "{e}");
        assert!(e.contains("--allow-high-fee"), "{e}");

        // ...and allowed WITH the flag (the explicit override).
        assert!(check_miner_fee(&draft(150_000_000), true).is_ok());

        // The bound itself passes; one sat over does not.
        assert!(check_miner_fee(&draft(100_000_000), false).is_ok());
        assert!(check_miner_fee(&draft(100_000_001), false).is_err());
    }

    /// P6-F005 (finding 005): the `--fee-rate` refusal text names the
    /// limit and the unit ("1,000 sat/vB") and the presets' units. P6-V06:
    /// Minimum 1 (the default) and Priority 2, the limit read from Core.
    /// P6-V06-F2: the limit keeps its thousands separator.
    #[test]
    fn fee_rate_refusal_names_the_limit_and_unit() {
        let msg = fee_rate_refusal(2_000);
        assert_eq!(
            msg,
            "fee rate 2000 sat/vB is above the max of 1,000 sat/vB (the presets are minimum 1, \
             priority 2 — Minimum is the default); lower --fee-rate"
        );
        assert_eq!(
            MAX_FEE_RATE_SAT_PER_VB,
            rl_core::api::FEE_RATE_MAX_SAT_PER_VB
        );
        assert_eq!(
            MAX_FEE_RATE_SAT_PER_VB, 1_000,
            "P6-F005's ceiling is unchanged"
        );
    }

    // -----------------------------------------------------------------------
    // P6-V25: `consolidate` after the unlock, over a scripted run. The lib
    // exposes only `run`, so these sit here rather than in `tests/it/`; the
    // process-level rules (auth, arguments, nothing changed) are in
    // `tests/it/consolidate.rs` and `tests/it/twofa.rs`.

    use rl_core::api::ConsolidationRound;
    use std::cell::{Cell, RefCell};

    /// A scripted run: `consolidation_status` answers from `statuses`, one
    /// per poll (the last one repeats), or `stopped` once Stop was called —
    /// the shapes the round runner reports (spec §3).
    struct Scripted {
        plan: ConsolidationPlan,
        statuses: RefCell<Vec<ConsolidationStatus>>,
        stopped: Option<ConsolidationStatus>,
        /// Polls (1-based) at which Ctrl-C is pressed.
        ctrl_c_at: Vec<u32>,
        polls: Cell<u32>,
        confirms: Cell<u32>,
        listens: Cell<u32>,
        stops: Cell<u32>,
    }

    impl Scripted {
        fn new(plan: ConsolidationPlan, statuses: Vec<ConsolidationStatus>) -> Self {
            Self {
                plan,
                statuses: RefCell::new(statuses),
                stopped: None,
                ctrl_c_at: vec![],
                polls: Cell::new(0),
                confirms: Cell::new(0),
                listens: Cell::new(0),
                stops: Cell::new(0),
            }
        }
    }

    fn bump(c: &Cell<u32>) {
        c.set(c.get() + 1);
    }

    impl ConsolidationCalls for Scripted {
        fn plan(
            &self,
            _threshold_sats: u64,
            _destination: Option<Address>,
            _fee_rate: Option<u32>,
        ) -> Result<ConsolidationPlan, CoreError> {
            Ok(self.plan.clone())
        }
        fn confirm(&self, _plan: PlanId, _password: SecretString) -> Result<RunId, CoreError> {
            bump(&self.confirms);
            Ok(RunId(7))
        }
        fn listen_for_ctrl_c(&self) {
            bump(&self.listens);
        }
        fn ctrl_c_within(&self, _d: Duration) -> bool {
            bump(&self.polls);
            let n = self.polls.get();
            assert!(n < 200, "the run never ended (was Stop called?)");
            self.ctrl_c_at.contains(&n)
        }
        fn status(&self) -> Option<ConsolidationStatus> {
            if self.stops.get() > 0
                && let Some(s) = &self.stopped
            {
                return Some(s.clone());
            }
            let mut v = self.statuses.borrow_mut();
            if v.len() > 1 {
                Some(v.remove(0))
            } else {
                v.first().cloned()
            }
        }
        fn stop(&self) {
            bump(&self.stops);
        }
    }

    fn regtest() -> Params {
        Params::for_chain(Chain::Regtest)
    }

    /// A valid regtest address (the uncompressed vector e2e_regtest uses).
    const DEST: &str = "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx";

    /// A plan of `rounds` (`txs`, `inputs`, `fee`); no rounds = nothing to
    /// combine.
    fn plan_of(rounds: &[(u32, u32, u64)]) -> ConsolidationPlan {
        let fee: u64 = rounds.iter().map(|r| r.2).sum();
        ConsolidationPlan {
            id: (!rounds.is_empty()).then_some(PlanId(3)),
            threshold_sats: 200 * 100_000_000,
            destination: Address::parse(DEST, &regtest()).unwrap(),
            destination_label: Some("mining".into()),
            fee_rate_sats_per_vb: 1,
            coins: rounds.first().map_or(0, |r| r.1),
            total_in_sats: 150 * 100_000_000,
            total_fee_sats: fee,
            rounds: rounds
                .iter()
                .map(|&(txs, inputs, fee_sats)| ConsolidationRound {
                    txs,
                    inputs,
                    fee_sats,
                })
                .collect(),
            result_coins: u32::from(!rounds.is_empty()),
            skipped_uneconomic: 4,
            skipped_unconfirmed: 0,
            left_for_next_run: 0,
            remaining_under_threshold: 0,
            empty: rounds.is_empty().then_some(ConsolidationEmpty::NoCoins),
        }
    }

    /// Two rounds: 3 transactions of 1,500 coins, then 1 of their 3 outputs.
    fn two_rounds() -> ConsolidationPlan {
        plan_of(&[(3, 1_500, 222_000), (1, 3, 500)])
    }

    /// A status of the one-round run of [`two_rounds`] (P6-X44): three
    /// transactions, `sent` of them sent.
    fn st(sent: u32, end: Option<ConsolidationEnd>) -> ConsolidationStatus {
        ConsolidationStatus {
            progress: ConsolidationProgress {
                run: RunId(7),
                round: 1,
                rounds: 1,
                total: 3,
                sent,
                confirmed: 0,
                not_accepted: 0,
                not_sent: 0,
                coins_combined: sent * 500,
                coins_unchanged: 0,
                next_block_eta_unix: None,
                end,
                fee_too_low: false,
            },
            txs: vec![],
            last_reason: None,
        }
    }

    fn req(yes: bool, json: bool, allow_high_fee: bool) -> ConsolidateRequest {
        ConsolidateRequest {
            threshold_sats: 200 * 100_000_000,
            destination: None,
            fee_rate: None,
            allow_high_fee,
            yes,
            json,
        }
    }

    fn flow(s: &Scripted, r: &ConsolidateRequest) -> (i32, String) {
        let mut out = Vec::new();
        let code = consolidate_flow(s, r, Zeroizing::new("unused".into()), &regtest(), &mut out);
        (code, String::from_utf8(out).unwrap())
    }

    /// Spec §4's V25 row: without `--yes` the plan prints (this run's
    /// transactions, inputs and fee, the destination, the second-run note)
    /// and nothing is confirmed, so nothing is signed or sent. An empty
    /// plan confirms nothing even with `--yes`. P6-X44: the numbers are
    /// round 1's, not every round's.
    #[test]
    fn consolidate_without_yes_prints_the_plan_and_confirms_nothing() {
        let s = Scripted::new(two_rounds(), vec![st(3, Some(ConsolidationEnd::Completed))]);
        let (code, out) = flow(&s, &req(false, false, false));
        assert_eq!(code, EXIT_OK);
        assert_eq!(s.confirms.get(), 0, "confirmed without --yes:\n{out}");
        assert_eq!(s.listens.get() + s.polls.get(), 0);
        for want in [
            "this run:     3 transaction(s), 1500 inputs",
            "fee:          222000 sat (0.00222000 RTM)",
            "result:       3 coin(s), 149.99778000 RTM",
            &format!("destination:  {DEST} (mining)"),
            "left out:     4 coin(s) cost more to spend than they hold",
            "One run will not finish consolidation: some of the new outputs will still be under \
             the threshold. After this run, wait for its transactions to confirm (usually 1 \
             block), then run the consolidation tool again.",
            "not started: nothing was signed or sent (pass --yes to sign and send)",
        ] {
            assert!(out.contains(want), "missing {want:?} in:\n{out}");
        }
        for gone in ["round 2", "222500", "This needs"] {
            assert!(!out.contains(gone), "{gone:?} is still in:\n{out}");
        }
        // Nothing ran, so no warning yet.
        assert!(!out.contains("Warning:"), "{out}");

        // --json: one strict object, `confirmed: false`, both rounds.
        let s = Scripted::new(two_rounds(), vec![]);
        let (code, out) = flow(&s, &req(false, true, false));
        assert_eq!(code, EXIT_OK);
        assert_eq!(s.confirms.get(), 0);
        assert_eq!(out.lines().count(), 1, "{out}");
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["event"], "plan");
        assert_eq!(v["confirmed"], false);
        assert_eq!(v["plan"]["rounds"].as_array().unwrap().len(), 2);
        assert_eq!(v["plan"]["rounds"][1]["inputs"], 3);
        assert_eq!(v["plan"]["destination"], DEST);
        assert_eq!(v["plan"]["total_fee_sats"], 222_500);

        // Nothing to combine: no confirm, even with --yes.
        let s = Scripted::new(plan_of(&[]), vec![]);
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_OK);
        assert_eq!(s.confirms.get(), 0);
        assert!(out.contains("nothing to combine"), "{out}");
    }

    /// Finding 005's bound over the fees of the run (round 1, the only
    /// round sent, P6-X44): above 1 RTM the plan is refused before anything
    /// is signed, unless `--allow-high-fee`. A later round's fee is not
    /// this run's.
    #[test]
    fn consolidate_fee_above_the_bound_refuses_unless_allowed() {
        let high = || plan_of(&[(1, 600, 100_000_001), (1, 2, 500)]);
        let done = || vec![st(3, Some(ConsolidationEnd::Completed))];
        // Round 1 inside the bound, both rounds together above it: this run
        // pays round 1 only.
        let s = Scripted::new(plan_of(&[(1, 600, 60_000_001), (1, 2, 40_000_000)]), done());
        assert_eq!(flow(&s, &req(true, false, false)).0, EXIT_OK);
        assert_eq!(s.confirms.get(), 1);

        let s = Scripted::new(high(), done());
        let (code, _) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(s.confirms.get(), 0, "signed above the bound");

        let s = Scripted::new(high(), done());
        let (code, _) = flow(&s, &req(true, false, true));
        assert_eq!(code, EXIT_OK);
        assert_eq!(s.confirms.get(), 1);

        // The bound itself passes.
        let s = Scripted::new(plan_of(&[(1, 600, 100_000_000)]), done());
        assert_eq!(flow(&s, &req(true, false, false)).0, EXIT_OK);
    }

    /// Exit 0 on Completed, else 3; one line per progress change (a repeated
    /// status prints nothing). P6-X44: after a run of a two-round plan that
    /// sent anything, the last line is the owner's warning, word for word —
    /// also after a stopped or partly refused run (C4: 2 of 3 sent leaves
    /// outputs under the threshold too); not after a failed run (nothing
    /// sent), and not after a one-round plan. Red (C4): the base warned
    /// after Completed only.
    #[test]
    fn consolidate_exit_codes_follow_the_runs_end() {
        let ends = [
            (
                ConsolidationEnd::Completed,
                EXIT_OK,
                "done: every transaction was sent",
                3,
            ),
            (ConsolidationEnd::Stopped, EXIT_STORE, "stopped:", 2),
            (ConsolidationEnd::Partial, EXIT_STORE, "partly done:", 2),
        ];
        for (end, want, words, sent) in ends {
            let s = Scripted::new(
                two_rounds(),
                vec![
                    st(1, None),
                    st(1, None),
                    st(2, None),
                    st(2, None),
                    st(sent, Some(end)),
                ],
            );
            let (code, out) = flow(&s, &req(true, false, false));
            assert_eq!(code, want, "{end:?}:\n{out}");
            assert_eq!(s.confirms.get(), 1);
            assert_eq!(
                s.listens.get(),
                1,
                "Ctrl-C handler installed after the confirm"
            );
            let progress: Vec<&str> = out.lines().filter(|l| l.starts_with("sending:")).collect();
            assert_eq!(
                progress,
                ["sending: 1 of 3 sent", "sending: 2 of 3 sent"],
                "one line per change:\n{out}"
            );
            assert!(out.contains("signed 3 transaction(s); sending."), "{out}");
            assert!(
                !out.contains("next block"),
                "no block is waited for:\n{out}"
            );
            assert!(out.contains(words), "{end:?}:\n{out}");
            assert_eq!(
                out.lines().last(),
                Some(WARNING),
                "{end:?}: the warning is the last line exactly after a run that sent \
                 something:\n{out}"
            );
            assert_eq!(out.matches("Warning:").count(), 1, "{out}");
        }

        // Failed: nothing went out, so nothing is under the threshold yet.
        let s = Scripted::new(
            two_rounds(),
            vec![st(0, None), st(0, Some(ConsolidationEnd::Failed))],
        );
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_STORE, "{out}");
        assert!(out.contains("not done: nothing was sent"), "{out}");
        assert!(!out.contains("Warning:"), "Failed: no warning:\n{out}");

        // One round: nothing is left under the threshold, so no warning.
        let s = Scripted::new(
            plan_of(&[(2, 1_200, 180_000)]),
            vec![st(2, Some(ConsolidationEnd::Completed))],
        );
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_OK);
        assert!(!out.contains("Warning:"), "{out}");
    }

    /// P6-X47b (the owner, 11-26 16:3x, P6-X44-d1 F4): a one-round run also
    /// ends with the warning when its plan counted inputs that are not
    /// confirmed yet and it sent something (an earlier run's outputs still
    /// wait for a block), in both modes; with none counted, or after a
    /// Failed run (nothing sent), there is none. Red: the warning keyed on
    /// the plan's rounds alone.
    #[test]
    fn a_one_round_run_warns_while_the_plan_counted_unconfirmed_inputs() {
        let one_round = |unconfirmed: u32| {
            let mut p = plan_of(&[(1, 3, 500)]);
            p.skipped_unconfirmed = unconfirmed;
            p
        };
        for end in [ConsolidationEnd::Completed, ConsolidationEnd::Partial] {
            let s = Scripted::new(one_round(3), vec![st(1, Some(end))]);
            let (_, out) = flow(&s, &req(true, false, false));
            assert_eq!(
                out.lines().last(),
                Some(WARNING),
                "{end:?}: the warning is the last line:\n{out}"
            );
            assert_eq!(out.matches("Warning:").count(), 1, "exactly once:\n{out}");
        }
        let s = Scripted::new(one_round(3), vec![st(1, Some(ConsolidationEnd::Completed))]);
        let (_, lines) = flow(&s, &req(true, true, false));
        let end: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(end["warning"], WARNING, "{lines}");

        let s = Scripted::new(one_round(0), vec![st(1, Some(ConsolidationEnd::Completed))]);
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_OK);
        assert!(
            !out.contains("Warning:"),
            "none unconfirmed: no warning:\n{out}"
        );

        let s = Scripted::new(one_round(3), vec![st(0, Some(ConsolidationEnd::Failed))]);
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_STORE, "{out}");
        assert!(!out.contains("Warning:"), "Failed: no warning:\n{out}");
    }

    /// P6-X61 C1: after a one-round run, a lone unconfirmed input worth
    /// moving is nothing to combine, so no warning in either mode; with one
    /// of this run's outputs still under the threshold they make two, and
    /// the warning comes. Red: the warning keyed on any unconfirmed count.
    #[test]
    fn a_lone_unconfirmed_input_is_no_reason_to_run_again() {
        let one_round = |unconfirmed: u32, under: u32| {
            let mut p = plan_of(&[(1, 3, 500)]);
            p.skipped_unconfirmed = unconfirmed;
            p.remaining_under_threshold = under;
            p
        };
        let s = Scripted::new(
            one_round(1, 0),
            vec![st(1, Some(ConsolidationEnd::Completed))],
        );
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_OK, "{out}");
        assert!(
            !out.contains("Warning:"),
            "a lone unconfirmed input:\n{out}"
        );
        let s = Scripted::new(
            one_round(1, 0),
            vec![st(1, Some(ConsolidationEnd::Completed))],
        );
        let (_, lines) = flow(&s, &req(true, true, false));
        let end: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(end["warning"], Value::Null, "{lines}");

        let s = Scripted::new(
            one_round(1, 1),
            vec![st(1, Some(ConsolidationEnd::Completed))],
        );
        let (_, out) = flow(&s, &req(true, false, false));
        assert_eq!(out.lines().last(), Some(WARNING), "two inputs:\n{out}");
    }

    /// P6-X61 C2: a one-round run capped at 100 transactions, with inputs
    /// left over, says so right after the end's head in the plan summary's
    /// words (`--json`: the end's `left_for_next_run`), with no "run again"
    /// warning (those inputs need no wait); none left, no line. Red: the end
    /// said nothing of them.
    #[test]
    fn inputs_left_past_the_cap_are_named_at_the_end() {
        let capped = |left: u32| {
            let mut p = plan_of(&[(100, 50_000, 180_000)]);
            p.left_for_next_run = left;
            p
        };
        let s = Scripted::new(
            capped(2_500),
            vec![st(3, Some(ConsolidationEnd::Completed))],
        );
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_OK, "{out}");
        let lines: Vec<&str> = out.lines().collect();
        let head = lines
            .iter()
            .position(|l| l.starts_with("done: "))
            .expect("the end's head");
        assert_eq!(
            lines.get(head + 1),
            Some(&"2500 inputs are left for the next run."),
            "{out}"
        );
        assert!(!out.contains("Warning:"), "no wait is needed:\n{out}");

        let s = Scripted::new(capped(1), vec![st(3, Some(ConsolidationEnd::Completed))]);
        let (_, out) = flow(&s, &req(true, false, false));
        assert!(
            out.contains("\n1 input is left for the next run.\n"),
            "{out}"
        );

        let s = Scripted::new(
            capped(2_500),
            vec![st(3, Some(ConsolidationEnd::Completed))],
        );
        let (_, lines) = flow(&s, &req(true, true, false));
        let end: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(end["left_for_next_run"], 2_500, "{lines}");

        let s = Scripted::new(capped(0), vec![st(3, Some(ConsolidationEnd::Completed))]);
        let (_, out) = flow(&s, &req(true, false, false));
        assert!(!out.contains("left for the next run"), "{out}");
    }

    /// The owner's words (11-26), as the GUI's popup says them.
    const WARNING: &str = "Warning: Some outputs were below your chosen consolidation threshold. \
                           If you want to complete consolidation, you must wait for these \
                           transactions to confirm (usually 1 block) and then run the \
                           consolidation process again.";

    /// P6-X06 (finding 207): a run that ended with `fee_too_low` prints the
    /// hint with Core's Priority preset (2 sat/vB), not the stale 5; the
    /// `--json` end keeps its `fee_too_low` field.
    #[test]
    fn consolidate_fee_refusal_hint_names_the_priority_preset() {
        let ended = || {
            let mut s = st(0, Some(ConsolidationEnd::Failed));
            s.progress.not_accepted = 4;
            s.progress.fee_too_low = true;
            s.last_reason = Some("tx: min relay fee not met".into());
            s
        };
        let priority = rl_core::api::FEE_PRESETS_SAT_PER_VB[1];
        let s = Scripted::new(plan_of(&[(2, 1_200, 180_000)]), vec![ended()]);
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_STORE, "{out}");
        assert!(
            out.contains("last refusal: tx: min relay fee not met"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "plan again with a higher --fee-rate (priority is {priority} sat/vB)"
            )),
            "{out}"
        );
        assert!(!out.contains("priority is 5"), "{out}");

        let s = Scripted::new(plan_of(&[(2, 1_200, 180_000)]), vec![ended()]);
        let (code, out) = flow(&s, &req(true, true, false));
        assert_eq!(code, EXIT_STORE, "{out}");
        let end: serde_json::Value = out
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["event"] == "end")
            .unwrap_or_else(|| panic!("no end object:\n{out}"));
        assert_eq!(end["progress"]["fee_too_low"], true, "{end}");
    }

    /// Ctrl-C = Stop (spec §3.3), through the handler's seam (a real SIGINT
    /// needs a confirmed live run; V27's regtest e2e has one): the first
    /// press calls Stop once, a second press does not call it again, and
    /// the command waits for the run's own end (the broadcast in flight
    /// finishes) before it exits 3.
    #[test]
    fn consolidate_ctrl_c_stops_the_run_once_and_waits_for_its_end() {
        let mut s = Scripted::new(two_rounds(), vec![st(1, None)]);
        s.stopped = Some(st(1, Some(ConsolidationEnd::Stopped)));
        s.ctrl_c_at = vec![2, 3];
        // The press at poll 3 never comes: poll 2 stops, the next status ends.
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_STORE);
        assert_eq!(s.stops.get(), 1, "{out}");
        assert!(
            out.contains("stopping: the transaction being sent finishes"),
            "{out}"
        );
        assert!(out.contains("stopped: 1 of 3 sent"), "{out}");

        // Stop is idempotent in Core, but the CLI asks once even when the run
        // takes a while to report its end (here at the 6th status read) and
        // Ctrl-C is pressed again meanwhile.
        let mut running = vec![st(1, None); 5];
        running.push(st(1, Some(ConsolidationEnd::Stopped)));
        let mut s = Scripted::new(two_rounds(), running);
        s.ctrl_c_at = vec![2, 3, 4];
        let (code, out) = flow(&s, &req(true, false, false));
        assert_eq!(code, EXIT_STORE);
        assert_eq!(s.stops.get(), 1, "{out}");
    }

    /// `--json` with `--yes`: one strict object per line — the plan (after
    /// the confirm), each progress change, the end with its code. P6-X44:
    /// the end carries `warning` (the words after a two-round plan's run
    /// that sent anything, else `null`).
    #[test]
    fn consolidate_json_lines_are_strict_objects() {
        let mut done = st(3, Some(ConsolidationEnd::Completed));
        done.txs = vec![rl_core::api::ConsolidationTx {
            round: 1,
            txid: Txid::from_stored([7; 32]),
            inputs: 600,
            fee_sats: 88_844,
            state: ConsolidationTxState::Confirmed,
        }];
        let s = Scripted::new(two_rounds(), vec![st(1, None), st(2, None), done]);
        let (code, out) = flow(&s, &req(true, true, false));
        assert_eq!(code, EXIT_OK);
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect();
        let events: Vec<&str> = lines.iter().map(|v| v["event"].as_str().unwrap()).collect();
        assert_eq!(events, ["plan", "progress", "progress", "end"], "{out}");
        assert_eq!(lines[0]["confirmed"], true);
        assert_eq!(lines[0]["run"], 7);
        assert_eq!(lines[2]["progress"]["sent"], 2);
        assert_eq!(lines[3]["warning"], WARNING);
        let s = Scripted::new(
            plan_of(&[(2, 1_200, 180_000)]),
            vec![st(2, Some(ConsolidationEnd::Completed))],
        );
        let (_, one) = flow(&s, &req(true, true, false));
        let end: Value = serde_json::from_str(one.lines().last().unwrap()).unwrap();
        assert_eq!(
            (&end["event"], &end["warning"]),
            (&json!("end"), &Value::Null)
        );
        assert_eq!(lines[3]["ok"], true);
        assert_eq!(lines[3]["code"], 0);
        assert_eq!(lines[3]["end"], "completed");
        assert_eq!(lines[3]["txs"][0]["state"], "confirmed");
        assert_eq!(lines[3]["txs"][0]["inputs"], 600);
    }

    /// P6-X44: a progress line has the counts and no countdown, also when
    /// a status carries an estimate.
    #[test]
    fn consolidate_progress_has_no_block_countdown() {
        let mut p = st(2, None).progress;
        p.next_block_eta_unix = Some(1_107);
        p.not_accepted = 1;
        assert_eq!(progress_text(&p), "sending: 2 of 3 sent, 1 not accepted");
    }

    /// P6-X88c C2: a refused CONSOLIDATION confirm shows its own line, not
    /// Send's "Not enough funds: this send needs…" (a round-1 coin locked
    /// after the plan is refused before anything is signed). Every other
    /// confirm refusal keeps Core's own text.
    #[test]
    fn a_refused_consolidation_confirm_names_the_locked_collateral() {
        let e = CoreError::CollateralLocked {
            outpoint: rl_core::OutPoint {
                txid: Txid::ZERO,
                vout: 0,
            },
        };
        assert_eq!(
            consolidate_confirm_error_message(&e),
            "A coin in this plan is a locked smartnode collateral. Nothing was sent."
        );
        // Every other command's confirm keeps Core's own sentence.
        assert_eq!(confirm_error_message(&e), e.to_string());
        // Every other consolidation refusal keeps the shared text.
        assert_eq!(
            consolidate_confirm_error_message(&CoreError::WrongPassword),
            CoreError::WrongPassword.to_string()
        );
        assert_eq!(
            consolidate_confirm_error_message(&CoreError::SpendingWindowClosed),
            confirm_error_message(&CoreError::SpendingWindowClosed)
        );
    }
}
