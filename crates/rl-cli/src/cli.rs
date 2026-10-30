//! The clap front-end: subcommand model, argument validation, exit codes
//! and output formatting (PLAN §4.2: every feature scriptable, `--json`
//! strict mode — one JSON object on stdout, nothing else).
//!
//! ## Process shape (v0)
//!
//! One-shot: resolve the data dir → pre-checks (name, password, wallet
//! state) → `Core::start` (**synchronous**, called outside any runtime) →
//! one current-thread [`Runtime`] (card decision 2026-10-29: no macros,
//! no multi-thread runtime) → `block_on` the async [`Core`] calls →
//! `Core::shutdown` exactly once (via [`CoreGuard`], whatever the exit
//! path) → exit code.
//!
//! Boundary types (`Chain`, `Params`, `Address`, …) arrive through
//! `rl-core`'s re-exports (PLAN §4.3; card P2-B4-2 contract decision).
//!
//! ## Secret discipline (AGENTS.md rule 8)
//!
//! The one-time mnemonic is shown **exactly once** in human mode with an
//! explicit "shown once" line and appears exactly once as the `mnemonic`
//! field in `--json` output; passwords come from `--password` or
//! `$RL_VAULT_PASSWORD` and are never echoed into output or errors (all
//! error text is user-safe `Display` text from the frozen API or this
//! module's own messages).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum, error::ErrorKind};
use rl_core::{
    Chain, Params,
    api::{
        Core, CoreConfig, CoreError, CreateWallet, RestoreSource, RestoreWallet, SecretString,
        WalletInfo,
    },
    stored_account_xpub,
};
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_VAULT: i32 = 2;
pub const EXIT_STORE: i32 = 3;
pub const EXIT_IMPORT: i32 = 4;

const EXIT_CODES_EPILOGUE: &str = "\
EXIT CODES
  0  ok
  1  usage error (bad arguments, missing input)
  2  vault / wrong password
  3  store error (I/O, no wallet, wallet already exists, runtime)
  4  import parse error (restore/import source is malformed)";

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
    /// Print a fresh receive address (next unused external).
    Address(AddressArgs),
    /// Print the wallet's account xpub (v0 shortcut — see help epilogue).
    Xpub(XpubArgs),
    /// Print the CLI version (no runtime; used by the BENCH cold-start line).
    Version(VersionArgs),
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Wallet name (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, value_name = "PW")]
    pub password: Option<String>,
    /// Optional BIP39 passphrase.
    #[arg(long, value_name = "PP")]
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
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, value_name = "PW")]
    pub password: Option<String>,
    /// BIP39 passphrase (applies to `--words`).
    #[arg(long, value_name = "PP")]
    pub passphrase: Option<String>,
    /// A `dumpwallet` file (spec 13 format).
    #[arg(long, group = "source", value_name = "PATH")]
    pub file: Option<PathBuf>,
    /// An inline WIF private key.
    #[arg(long, group = "source", value_name = "WIF")]
    pub wif: Option<String>,
    /// Inline BIP39 mnemonic words (12-24, space-separated).
    #[arg(long, group = "source", value_name = "WORDS")]
    pub words: Option<String>,
    /// An inline account xpub (watch-only).
    #[arg(long, group = "source", value_name = "XPUB")]
    pub xpub: Option<String>,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Wallet name (1-64 chars; no '/', '\\' or leading '.').
    #[arg(long, default_value = "main", value_name = "NAME")]
    pub name: String,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, value_name = "PW")]
    pub password: Option<String>,
    /// WIF file: the first non-comment line's first token is the WIF.
    #[arg(value_name = "WIF_FILE")]
    pub wif_file: PathBuf,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AddressArgs {
    /// Address-book label to attach to the returned address.
    #[arg(long, value_name = "LABEL")]
    pub label: Option<String>,
    /// Vault password: unlocks the keychain first (required for
    /// imported-key wallets; a wrong password exits 2).
    #[arg(long, value_name = "PW")]
    pub password: Option<String>,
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

fn dispatch(cli: &Cli) -> i32 {
    match &cli.cmd {
        Cmd::Version(a) => cmd_version(a.json),
        Cmd::Xpub(a) => cmd_xpub(cli, a),
        Cmd::Address(a) => cmd_address(cli, a),
        Cmd::Create(a) => cmd_create(cli, a),
        Cmd::Restore(a) => cmd_restore(cli, a),
        Cmd::Import(a) => cmd_import(cli, a),
    }
}

// ---------------------------------------------------------------------------
// shared plumbing

/// A non-empty environment variable value, if set.
fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.is_empty())
}

/// Default data dir (PLAN §4.6): flag, then `$RL_DATA_DIR`, then
/// `$XDG_DATA_HOME/raptorlite`, then `~/.local/share/raptorlite`.
fn resolve_data_dir(flag: &Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = flag {
        if p.as_os_str().is_empty() {
            return Err("empty --data-dir".into());
        }
        return Ok(p.clone());
    }
    if let Some(p) = env_nonempty("RL_DATA_DIR") {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = env_nonempty("XDG_DATA_HOME") {
        return Ok(PathBuf::from(p).join("raptorlite"));
    }
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join(".local/share/raptorlite"))
        .map_err(|_| {
            "cannot resolve default data dir: set --data-dir, $RL_DATA_DIR or $HOME".into()
        })
}

/// Wallet-name rules (mirror B4-1's `validate_wallet_name`): 1-64 bytes,
/// no `/`, `\` or NUL, no leading `.` (which would be a path escape inside
/// the wallets dir).
fn validate_name(name: &str) -> Result<(), String> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return Err(format!(
            "wallet name must be 1-64 characters (got {})",
            b.len()
        ));
    }
    if b.contains(&b'/') || b.contains(&b'\\') || b.contains(&0) {
        return Err("wallet name must not contain '/', '\\' or NUL".into());
    }
    if name.starts_with('.') {
        return Err("wallet name must not start with '.'".into());
    }
    Ok(())
}

/// The vault password value (`--password` first, then `$RL_VAULT_PASSWORD`).
/// The returned string is consumed into a `SecretString` at the API call —
/// it is never echoed.
fn vault_password(cli_value: Option<&str>) -> Result<String, String> {
    if let Some(p) = cli_value.map(str::trim).filter(|p| !p.is_empty()) {
        return Ok(p.to_string());
    }
    if let Some(p) = env_nonempty("RL_VAULT_PASSWORD") {
        return Ok(p);
    }
    Err("no vault password supplied: use --password or set RL_VAULT_PASSWORD".into())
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

/// Start a `Core` runtime for `data_dir`/`network` (frozen
/// `Core::start(cfg)`).
///
/// Called **outside** any tokio runtime (card decision 2026-10-29): a later
/// `rl-core` that builds its own runtime inside `start` must not be entered
/// from inside one. Config values per PLAN: `peer_limit` 8 (§5.3), no
/// SOCKS5 proxy, Electrum off (CLI v0 is local-only wallet work), paranoid
/// off (PLAN line 700 default).
fn start_core(data_dir: &Path, network: Network) -> Result<Core, CoreError> {
    let cfg = CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: network.chain(),
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    Core::start(cfg)
}

/// Owns a started [`Core`] plus its current-thread [`Runtime`].
///
/// Card decision 2026-10-29: one `tokio::runtime::Builder::new_current_thread()`
/// runtime per CLI process, driving the async `Core` surface via `block_on`
/// (no macros, no multi-thread runtime). The guard shuts the runtime down
/// exactly once — `Core::shutdown` is consuming — on whatever exit path the
/// command takes, so the DB WAL is flushed on both success and failure.
struct CoreGuard {
    core: Option<Core>,
    rt: Runtime,
}

impl CoreGuard {
    fn new(core: Core) -> Result<Self, String> {
        let rt = Builder::new_current_thread()
            .build()
            .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
        Ok(Self {
            core: Some(core),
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
}

impl Drop for CoreGuard {
    fn drop(&mut self) {
        if let Some(core) = self.core.take() {
            // `shutdown` consumes the runtime; a panic inside it would
            // surface at process exit regardless.
            self.rt.block_on(core.shutdown());
        }
    }
}

/// Map a [`CoreError`] to its exit code. `importing` flips `Other` — B4-1
/// maps importer/key-parse errors to `Other` — to exit 4; only safe for
/// restore/import, whose pre-checks already ruled out the other `Other`
/// sources (bad name, existing wallet).
fn core_exit_code(e: &CoreError, importing: bool) -> i32 {
    match e {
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
        print_json_line(&json!({
            "ok": true,
            "name": info.name,
            "created_at": info.created_at,
            "mnemonic": words,
            "xpub": info.xpub,
        }));
        return;
    }
    println!("wallet {kind}: {}", info.name);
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
    let text = fs::read_to_string(path).map_err(WifFileError::Io)?;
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
    let password = match vault_password(a.password.as_deref()) {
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
    let wif = match wif_from_file(&a.wif_file) {
        Ok(w) => w,
        Err(WifFileError::Io(e)) => {
            return report_error(
                &format!("failed to read WIF file {}: {e}", a.wif_file.display()),
                a.json,
                EXIT_STORE,
            );
        }
        Err(WifFileError::NoWif) => {
            return report_error(
                &format!("no WIF line found in {}", a.wif_file.display()),
                a.json,
                EXIT_IMPORT,
            );
        }
    };
    let core = match start_core(&data_dir, cli.network) {
        Ok(c) => c,
        Err(e) => return report_error(&e.to_string(), a.json, core_exit_code(&e, true)),
    };
    let guard = match CoreGuard::new(core) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = RestoreWallet {
        name: a.name.clone(),
        password: SecretString::new(password),
        source: RestoreSource::Wif(wif),
    };
    match guard
        .run(|c, rt| rt.block_on(c.restore_wallet(req)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("imported", &info, a.json);
            EXIT_OK
        }
        Err(e) => report_error(&e.to_string(), a.json, core_exit_code(&e, true)),
    }
}

fn cmd_create(cli: &Cli, a: &CreateArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref()) {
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
    let core = match start_core(&data_dir, cli.network) {
        Ok(c) => c,
        Err(e) => return report_error(&e.to_string(), a.json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = CreateWallet {
        name: a.name.clone(),
        password: SecretString::new(password),
        passphrase: a
            .passphrase
            .as_deref()
            .map(|p| SecretString::new(p.to_string())),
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

fn cmd_restore(cli: &Cli, a: &RestoreArgs) -> i32 {
    if let Err(m) = validate_name(&a.name) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    let password = match vault_password(a.password.as_deref()) {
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
    // Exactly one of --file/--wif/--words/--xpub is guaranteed by the clap
    // source group; all four reach B4-1's `restore_wallet`.
    let source = match (&a.file, &a.wif, &a.words, &a.xpub) {
        (Some(p), _, _, _) => RestoreSource::DumpFile(p.clone()),
        (_, Some(w), _, _) => RestoreSource::Wif(w.clone()),
        (_, _, Some(w), _) => RestoreSource::Mnemonic {
            words: w.clone(),
            passphrase: a
                .passphrase
                .as_deref()
                .map(|p| SecretString::new(p.to_string())),
        },
        (_, _, _, Some(x)) => RestoreSource::Xpub(x.clone()),
        // Unreachable (the clap group requires exactly one) — defensive
        // typed error rather than a panic.
        _ => {
            return report_error(
                "exactly one of --file, --wif, --words, --xpub is required",
                a.json,
                EXIT_USAGE,
            );
        }
    };
    let core = match start_core(&data_dir, cli.network) {
        Ok(c) => c,
        Err(e) => return report_error(&e.to_string(), a.json, core_exit_code(&e, true)),
    };
    let guard = match CoreGuard::new(core) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    let req = RestoreWallet {
        name: a.name.clone(),
        password: SecretString::new(password),
        source,
    };
    match guard
        .run(|c, rt| rt.block_on(c.restore_wallet(req)))
        .flatten()
    {
        Ok(info) => {
            print_wallet_result("restored", &info, a.json);
            EXIT_OK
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
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The guard cannot be exhausted here (drop runs only after this);
        // the typed fallback keeps the path panic-free regardless.
        match guard.run(|c, rt| rt.block_on(c.receive_address(label))) {
            Ok(a) => a,
            Err(e) => panic!("{e}"),
        }
    }));
    let addr = match res {
        Ok(a) => a,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "receive_address precondition violated".to_string());
            return Err(receive_failure_message(&msg, had_password));
        }
    };
    // Public display via the re-exported boundary types (PLAN §4.3).
    let params = Params::for_chain(network.chain());
    Ok(addr.display(&params))
}

/// A "no address source" failure on a locked imported-key wallet gets a
/// pointer at the fix (the typed message itself stays the API's).
fn receive_failure_message(msg: &str, had_password: bool) -> String {
    if !had_password && msg.contains("no address source") {
        format!("{msg} (pass --password to unlock the keychain)")
    } else {
        msg.to_string()
    }
}

fn cmd_address(cli: &Cli, a: &AddressArgs) -> i32 {
    let data_dir = match resolve_data_dir(&cli.data_dir) {
        Ok(d) => d,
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
    let core = match start_core(&data_dir, cli.network) {
        Ok(c) => c,
        Err(e) => return report_error(&e.to_string(), a.json, core_exit_code(&e, false)),
    };
    let guard = match CoreGuard::new(core) {
        Ok(g) => g,
        Err(m) => return report_error(&m, a.json, EXIT_STORE),
    };
    // Unlock if a password was given (wrong password -> exit 2). For HD
    // wallets the receive works while locked too (public derivation); the
    // unlock is what makes imported-key wallets derivable.
    if let Some(pw) = a.password.clone() {
        match guard
            .run(|c, rt| rt.block_on(c.unlock(SecretString::new(pw))))
            .flatten()
        {
            Ok(()) => {}
            Err(e) => return report_error(&e.to_string(), a.json, core_exit_code(&e, false)),
        }
    }
    match call_receive(&guard, cli.network, a.label.clone(), a.password.is_some()) {
        Ok(addr) => {
            if a.json {
                print_json_line(&json!({ "ok": true, "address": addr }));
            } else {
                println!("{addr}");
            }
            EXIT_OK
        }
        Err(m) => report_error(&m, a.json, EXIT_STORE),
    }
}
