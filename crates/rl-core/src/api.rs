//! The `rl-core` API contract — frozen in P0-06, PLAN §4.7 verbatim in
//! signatures.
//!
//! `Core` is the boundary CLI/GUI (and a future uniffi mobile binding) talk
//! to: it owns the tokio runtime, wires `rl-spv` ↔ `rl-wallet`, and emits
//! [`Event`]s on a broadcast channel. Every method here is a stub
//! (`unimplemented!()`) until the owning P2/P3 card lands; each body is
//! tracked in `docs/spec/P1-CHECKLIST.md`. After this freeze, signature
//! changes need a contract-change card reviewed by both lanes (PLAN §4.7).
//!
//! Secrets cross the API only as [`SecretString`] (zeroize-backed), whose
//! `Debug` never leaks the value (AGENTS.md rule 8).

use std::path::PathBuf;

// P4-B4-1 contract change: the outbound-service settings (PLAN §6.10) live
// in rl-services; re-exported so `Settings` names them without a qualifier.
pub use rl_services::{FiatPrice, IpfsPreviews, PreviewImage, ServicesSettings, UpdateInfo};

use rl_primitives::address::Address;
use rl_primitives::block::BlockHash;
use rl_primitives::network::{Chain, Params};
use rl_primitives::tx::{AssetMeta, AssetTransfer, OutPoint, Txid};
use rl_wallet::ledger::{Ledger, LedgerError};
use zeroize::{Zeroize, Zeroizing};

/// A secret value crossing the API (passwords, passphrases).
///
/// PLAN §4.7 spells this type `SecretString`; the dependency pinned by the
/// plan (`zeroize 1.9`) has no such type (it lives in the separate
/// `zeroize_string` crate, which this card does not add). `Zeroizing<String>`
/// provides the same guarantees PLAN line 651 requires — `Debug` prints
/// `Zeroizing(..)` never the contents, and the buffer is wiped on drop — so
/// the alias keeps the frozen signatures verbatim.
pub type SecretString = Zeroizing<String>;

// P6-V17a (finding 011): the lock state, the spending window and its proof.
pub use crate::lock_state::{LockStatus, ResetKind, SPEND_WINDOW_SECS, SpendProof};
// P6-V17b (finding 066): what a two-step unlock setup shows once.
pub use crate::second_factor::SecondFactorSetup;

// ---------------------------------------------------------------------------
// GUI read-only constants (P5-C1-1 decision 5): the GUI reads these and
// copies nothing — both derive from rl-wallet at compile time, so a
// preset or depth change lands here automatically.

/// Finality depth (confirmations toward "Final", §6.3) — re-export of
/// `rl_wallet::ledger::FINALITY_DEPTH` (6).
pub const FINALITY_DEPTH: u64 = rl_wallet::ledger::FINALITY_DEPTH;

/// Confirmations before a coinbase coin (a mining or smartnode reward, an
/// operator fee) can be spent (P6-X170) — re-export of
/// `rl_wallet::ledger::COINBASE_SPENDABLE_CONFIRMATIONS` (101), the rule the
/// Maturing balance uses.
pub const COINBASE_CONFIRMATIONS: u64 = rl_wallet::ledger::COINBASE_SPENDABLE_CONFIRMATIONS;

/// Fee presets in sat/vB — Minimum (the default) and Priority (PLAN §6.5;
/// P6-V06, finding 004, the owner, 11-22), `FeeRate`'s sat/kB presets
/// divided by 1,000: `[1, 2]`.
pub const FEE_PRESETS_SAT_PER_VB: [u32; 2] = [
    (rl_wallet::coinselect::FeeRate::MINIMUM.sat_per_kb() / 1_000) as u32,
    (rl_wallet::coinselect::FeeRate::PRIORITY.sat_per_kb() / 1_000) as u32,
];

/// The lowest fee rate a send may ask for, in sat/vB (1, the min relay
/// floor) — re-export of `rl_wallet::coinselect::FeeRate::MIN_SAT_PER_VB`,
/// the one definition (P6-V06, finding 068 item 2). The GUI's Custom field
/// and rl-cli's `--fee-rate` check read it; neither holds a copy.
pub const FEE_RATE_MIN_SAT_PER_VB: u32 = rl_wallet::coinselect::FeeRate::MIN_SAT_PER_VB;

/// The highest fee rate a send may ask for, in sat/vB (1,000; P6-F005's
/// hard ceiling) — re-export of
/// `rl_wallet::coinselect::FeeRate::MAX_SAT_PER_VB`, the one definition
/// (P6-V06, finding 068 item 2).
pub const FEE_RATE_MAX_SAT_PER_VB: u32 = rl_wallet::coinselect::FeeRate::MAX_SAT_PER_VB;

/// The P2PKH dust threshold in satoshi (546) — re-export of
/// `rl_wallet::coinselect::DUST_P2PKH`, the one definition (P6-V06,
/// finding 068 item 2): an output below it is refused, change below it
/// goes to the miner.
pub const DUST_SATS: u64 = rl_wallet::coinselect::DUST_P2PKH;

// ---------------------------------------------------------------------------
// configuration and errors

/// Startup configuration for [`Core::start`].
#[derive(Clone, Debug)]
pub struct CoreConfig {
    /// Data directory (PLAN §4.6: `~/.local/share/raptorlite/` by default).
    pub data_dir: PathBuf,
    /// Which network to run on.
    pub network: Chain,
    /// Outbound peer slots (PLAN §5.3: 8).
    pub peer_limit: u32,
    /// Optional SOCKS5 proxy URL (`socks5://host:port`) — the Electrum and
    /// online services traffic goes through it (PLAN §5.3); the P2P side
    /// honours it from P4F-12.
    pub socks5: Option<String>,
    /// Whether the Electrum fast path is enabled (PLAN §5.11).
    pub electrum_enabled: bool,
    /// Curated Electrum server addresses.
    pub electrum_servers: Vec<String>,
    /// Verify *everything* with GhostRider, in the background (PLAN §5.5;
    /// off by default).
    pub paranoid: bool,
}

/// Errors returned by `Core` operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreError {
    /// The runtime is not started (or has shut down).
    NotStarted,
    /// No wallet exists yet.
    NoWallet,
    /// A wallet with this name was not found.
    WalletNotFound(String),
    /// The wallet is locked and the operation needs the keychain.
    WalletLocked,
    /// The supplied password was rejected by the vault.
    WrongPassword,
    /// The wallet holds no BIP39 mnemonic (an xpub or WIF restore), so
    /// there are no words to export (P5-C1-2 decision 1).
    NoWords,
    /// The wallet's coins cannot cover the request.
    InsufficientFunds {
        /// Amount the spend needs, in satoshi.
        required_sats: u64,
        /// Spendable amount available, in satoshi.
        available_sats: u64,
    },
    /// An address book name was refused by [`Core::set_label`] (P5-FX-025):
    /// it is not 1–64 visible characters, or it contains a control
    /// character (the string is the user-safe reason).
    BadLabel(String),
    /// `set_label` refused to overwrite an existing CONTACT label without
    /// the replace flag (P6-BOOK-1): the address is already saved under
    /// `existing`. Own-address labels upsert without the flag (they are
    /// the wallet's own, not a contact's name).
    LabelAlreadySaved {
        /// The name the address is already saved under.
        existing: String,
    },
    /// The node rejected a broadcast (fee, policy, finality).
    ///
    /// P6-X83 (contract change, a1 GPT part1 F4): `fee` is the typed fee
    /// flag. It is true only when every refusal carried Core's fee code
    /// (0x42, rl-spv's vote rule); the Priority re-send offer reads it, never
    /// the `reason` text (a peer's words, shown as they are).
    BroadcastRejected {
        /// The peer's reject text, cleaned (printable ASCII, capped).
        reason: String,
        /// Every refusal was for the fee (wire code 0x42).
        fee: bool,
    },
    /// A draft id that does not exist (expired or never built).
    UnknownDraft,
    /// The asset's `referenceHash` is not a CID (PLAN §6.10; P4-B4-2).
    NotACid(String),
    /// A service fetch failed (the string is a user-safe description;
    /// PLAN §6.10; P4-B4-2).
    Service(String),
    /// I/O failure (data dir, DB, network).
    Io(String),
    /// A future unlock trigger exceeds the duration its `long_lock`
    /// override tier allows (P4F-1); the message names the tier needed.
    FutureTriggerTooLong {
        /// The smallest tier that covers the requested triggers.
        needed: LongLockOverride,
    },
    /// `new_receive_address` refused to allocate: `count` consecutive
    /// external addresses are already unused (P5-FX-019a, the owner's D7).
    /// The brake keeps every handed-out address inside the words-restore
    /// gap (50), so a restore from the words still reaches a payment.
    TooManyUnused {
        /// How many consecutive external addresses were unused at refusal.
        count: u32,
    },
    /// No Electrum server is configured (P5-FX-024b, Fable 024 item 2):
    /// `resolve_asset` needs at least one to ask, and there is none to
    /// name in the GUI's verify sheet.
    NoElectrumServers,
    /// A new wallet password was refused by the password rules (finding
    /// 064, v1); the [`PasswordProblem`] names the first rule it breaks.
    WeakPassword(PasswordProblem),
    /// Another Raptor Lite process already holds this data dir's
    /// single-instance lock (finding 012, v1).
    AlreadyRunning,
    /// The send would need more inputs than fit in one standard
    /// transaction (finding 026, v1); `coins` is how many it would need.
    TxTooLarge {
        /// How many coins the transaction would have to spend.
        coins: usize,
    },
    /// A node refused the send for its fee (finding 004, v1); the GUI
    /// offers "Send again at Priority".
    FeeTooLow,
    /// The send names unique asset ids the wallet does not hold (finding
    /// 027, v1).
    UniqueIdsNotHeld {
        /// The unique ids that are not in the wallet.
        ids: Vec<u64>,
    },
    /// Unlock needs the second-step code as well as the password
    /// (finding 066, v1).
    SecondFactorRequired,
    /// The second-step code was wrong (finding 066, v1). Also the one
    /// answer of a failed reset, whichever of its inputs was wrong.
    SecondFactorWrong,
    /// No code is looked at for `seconds`: too many wrong second-step
    /// codes, or the code typed was right but already used (a code works
    /// once; the seconds then run to the next one) (finding 066, v1).
    SecondFactorWait {
        /// Seconds until the next try is allowed.
        seconds: u64,
    },
    /// This computer's clock is more than two minutes off the latest
    /// block time, so a time-based code cannot be checked (finding 066,
    /// v1).
    ClockOff,
    /// The spending window is closed: sending needs the code or password
    /// again (finding 011, v1).
    SpendingWindowClosed,
    /// The stored receive xpub no longer matches the vault (finding 047,
    /// v1): the wallet file was changed outside Raptor Lite.
    WalletFileChanged,
    /// [`Core::backup_wallet`] never writes over a file: one with the
    /// chosen name is already there (finding 065 A, P6-V23).
    BackupFileExists,
    /// [`Core::restore_backup`]: the file is not a Raptor Lite backup, or
    /// it is damaged (its envelope or its wallet data failed a check).
    /// Nothing was written (finding 065 A, P6-V23).
    BackupDamaged,
    /// [`Core::restore_backup`]: the backup was made by a newer version of
    /// Raptor Lite (a newer file format or wallet schema). Nothing was
    /// written (finding 065 A, P6-V23).
    BackupTooNew,
    /// [`Core::restore_backup`]: the backup holds a wallet this data
    /// folder already has (the same account xpub) (finding 065 A, P6-V23).
    WalletAlreadyHere,
    /// [`Core::restore_backup`]: the file is in backup format version 1,
    /// which only test builds wrote and which cannot be checked for
    /// changes (an unkeyed checksum). It is never read; the user makes a
    /// new backup from the wallet. Nothing was written (closing-review
    /// finding 201, P6-X02; the owner, 11-24).
    BackupOldFormat,
    /// [`Core::backup_wallet`]: the target is inside the data folder,
    /// where a backup named `*.sqlite` would be a second wallet file that
    /// stops every later start. Refused before the password is judged
    /// (delta review a3 F1, P6-X29).
    BackupInDataFolder,
    /// P6-X88 (contract change, card brief): a draft needs a LOCKED
    /// smartnode collateral coin — the locked coin would cover what the
    /// spendable coins cannot ("Not enough funds" says so), or a coin
    /// locked after its draft was made reached the confirm. The outpoint
    /// names the coin. Unlocking is per coin
    /// ([`Core::set_collateral_locked`]).
    CollateralLocked {
        /// The locked collateral coin.
        outpoint: OutPoint,
    },
    /// [`Core::plan_consolidation`]: the wallet's scan has not settled yet
    /// (the latest sync below its target, or a range below the store base
    /// not covered: the onboarding screens' gate), so the coin list may
    /// still change: no plan is made until it settles (P6-X61, the owner
    /// 11-27). Nothing is stored.
    StillSyncing,
    /// [`Core::draft_send`] (Send and Send all), the redraft, the sweeps
    /// asset sends, the asset create and the mint: the wallet's SAVED
    /// first-scan-pending flag is set — restore and key import write it,
    /// and the round that ends with the scan settled clears it (not
    /// paused, marker at tip, no floor; reachable by `rl sync`). It survives a restart and covers the cases the live
    /// sync line cannot (restore right before shutdown, a paused first
    /// scan, every app start of an already-settled wallet — X77 review
    /// C1-C2, the owner, 11-28). No key (created or older wallets) is
    /// allowed; an unreadable ledger refuses (fail closed). The
    /// consolidation plan checks it too and refuses with X61's
    /// [`CoreError::StillSyncing`]. Nothing else is stored.
    FirstScanPending,
    /// Anything else (the string is a user-safe description).
    Other(String),
}

/// Why a new wallet password was refused ([`CoreError::WeakPassword`],
/// finding 064, v1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordProblem {
    /// The password is empty.
    Empty,
    /// The password is only spaces or other whitespace.
    AllWhitespace,
    /// Fewer than 12 characters.
    TooShort,
    /// More than 256 characters.
    TooLong,
    /// No upper-case letter.
    NoUpper,
    /// No lower-case letter.
    NoLower,
    /// No digit.
    NoDigit,
    /// No special character.
    NoSpecial,
    /// On the common-password list.
    Common,
    /// Contains the wallet's name.
    ContainsWalletName,
}

impl std::fmt::Display for PasswordProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PasswordProblem::Empty => "Enter a password.",
            PasswordProblem::AllWhitespace => "The password cannot be only spaces.",
            PasswordProblem::TooShort => "The password needs at least 12 characters.",
            PasswordProblem::TooLong => "The password can have at most 256 characters.",
            PasswordProblem::NoUpper => "The password needs an upper-case letter.",
            PasswordProblem::NoLower => "The password needs a lower-case letter.",
            PasswordProblem::NoDigit => "The password needs a number.",
            PasswordProblem::NoSpecial => "The password needs a special character, such as ! or #.",
            PasswordProblem::Common => "This password is too common. Choose another.",
            // 064 DECIDED: a common password and one containing the wallet name get the same one line.
            PasswordProblem::ContainsWalletName => "This password is too common. Choose another.",
        })
    }
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::NotStarted => write!(f, "core runtime is not started"),
            CoreError::NoWallet => write!(f, "no wallet"),
            CoreError::WalletNotFound(name) => write!(f, "wallet {name:?} not found"),
            CoreError::WalletLocked => write!(f, "wallet is locked"),
            CoreError::WrongPassword => write!(f, "wrong password"),
            CoreError::NoWords => write!(
                f,
                "this wallet has no BIP39 words to export (it was restored from an xpub or a WIF key)"
            ),
            CoreError::InsufficientFunds {
                required_sats,
                available_sats,
            } => write!(
                f,
                "insufficient funds: need {required_sats}, have {available_sats}"
            ),
            CoreError::BadLabel(reason) => write!(f, "address book name rejected: {reason}"),
            CoreError::LabelAlreadySaved { existing } => {
                write!(
                    f,
                    "address is already saved as \"{existing}\" (pass replace to overwrite)"
                )
            }
            CoreError::BroadcastRejected { reason, .. } => {
                write!(f, "broadcast rejected: {reason}")
            }
            CoreError::UnknownDraft => write!(f, "unknown draft id"),
            CoreError::NotACid(cid) => write!(f, "not a CID: {cid}"),
            CoreError::Service(msg) => write!(f, "service error: {msg}"),
            CoreError::Io(msg) => write!(f, "I/O error: {msg}"),
            CoreError::FutureTriggerTooLong { needed } => match needed {
                LongLockOverride::OverOneYear => write!(
                    f,
                    "future unlock trigger exceeds one year; pass long_lock >= LongLockOverride::OverOneYear (CLI: --allow-long-lock)"
                ),
                LongLockOverride::OverTenYears => write!(
                    f,
                    "future unlock trigger exceeds ten years; pass long_lock >= LongLockOverride::OverTenYears (CLI: --allow-long-lock --allow-very-long-lock)"
                ),
                LongLockOverride::None => {
                    write!(f, "future unlock trigger exceeds the allowed duration")
                }
            },
            CoreError::TooManyUnused { count } => write!(
                f,
                "you already have {count} unused receive addresses; reuse one of them, or wait for a payment before asking for another"
            ),
            CoreError::NoElectrumServers => write!(f, "no electrum servers are configured"),
            CoreError::WeakPassword(problem) => write!(f, "{problem}"),
            CoreError::AlreadyRunning => {
                write!(f, "Raptor Lite is already running with this wallet folder.")
            }
            // 026 DECIDED (the owner, 11-22): exactly this sentence; the GUI adds the "Open Input Consolidation"
            // button. `coins` stays in the variant for logs and the GUI, not in the message.
            CoreError::TxTooLarge { .. } => write!(
                f,
                "This wallet has too many small coins to send in one transaction."
            ),
            CoreError::FeeTooLow => write!(
                f,
                "The network refused this send because its fee is too low. Send again at Priority."
            ),
            CoreError::UniqueIdsNotHeld { ids } => {
                let list: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
                let noun = if ids.len() == 1 { "id" } else { "ids" };
                write!(
                    f,
                    "This wallet does not hold unique {noun} {}.",
                    list.join(", ")
                )
            }
            CoreError::SecondFactorRequired => {
                write!(f, "Enter the code from your authenticator app.")
            }
            CoreError::SecondFactorWrong => write!(f, "That code is not right. Try again."),
            CoreError::SecondFactorWait { seconds } => {
                // One wording for both uses (P6-V17b): a wait after wrong
                // codes, and a right code that was already used.
                let unit = if *seconds == 1 { "second" } else { "seconds" };
                write!(f, "Wait {seconds} {unit}, then enter a new code.")
            }
            CoreError::ClockOff => write!(f, "Check this computer's date and time."),
            CoreError::SpendingWindowClosed => {
                write!(f, "Sending needs your code (or password).")
            }
            CoreError::WalletFileChanged => write!(
                f,
                "The wallet file was changed outside Raptor Lite and no longer matches. Restore the wallet from its words or a backup."
            ),
            // P6-V23 (finding 065 A): plain words the GUI shows as they are; never a path.
            CoreError::BackupFileExists => write!(
                f,
                "A file with this name is already there. Choose another name or folder."
            ),
            CoreError::BackupDamaged => write!(
                f,
                "This file is not a Raptor Lite backup, or it is damaged."
            ),
            CoreError::BackupTooNew => write!(
                f,
                "This backup was made by a newer version of Raptor Lite. Update Raptor Lite, then restore it."
            ),
            CoreError::WalletAlreadyHere => write!(f, "This wallet is already on this computer."),
            CoreError::BackupOldFormat => write!(
                f,
                "This backup was made by an early test version of Raptor Lite and can't be restored. Open the wallet in Raptor Lite and make a new backup."
            ),
            CoreError::BackupInDataFolder => {
                write!(f, "Choose a folder outside Raptor Lite's data folder.")
            }
            // P6-X88: plain words the GUI shows as they are.
            CoreError::CollateralLocked { .. } => write!(
                f,
                "Not enough funds: this send needs the locked smartnode collateral. Unlock it in Tools only if you mean to end that smartnode."
            ),
            CoreError::StillSyncing => write!(
                f,
                "The wallet is still syncing. Consolidation can start once it is synced."
            ),
            // P6-X77: the send form's words for the same unsettled state
            // (the first scan's coin list may still change).
            CoreError::FirstScanPending => write!(
                f,
                "The wallet is still syncing. You can send once it is synced."
            ),
            CoreError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CoreError {}

/// BIP39 word-check failure ([`Core::check_words`], P5-C1-1 decision 3) —
/// the positional detail the onboarding word entry (PLAN §7.2) shows. The
/// check runs through rl-wallet's mnemonic parser, so the GUI never
/// touches wallet crypto; the error carries positions and categories
/// only, never the words themselves (AGENTS rule 8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WordError {
    /// A word at `position` (0-indexed) is not in the BIP39 vocabulary.
    Unknown {
        /// 0-indexed position of the offending word.
        position: usize,
    },
    /// The word count is not a valid BIP39 count (12–24 in steps of 3).
    Count,
    /// The checksum word is wrong for the entropy the words encode.
    Checksum,
}

impl std::fmt::Display for WordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WordError::Unknown { position } => {
                write!(f, "unknown word at position {position}")
            }
            WordError::Count => write!(f, "bad word count"),
            WordError::Checksum => write!(f, "bad checksum"),
        }
    }
}

impl std::error::Error for WordError {}

// ---------------------------------------------------------------------------
// snapshot values (cheap, cached)

/// Header-sync phase (PLAN §5.2–5.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
    /// Nothing running yet.
    Idle,
    /// Fetching/linking headers to tip.
    Headers,
    /// Bloom-scanning for wallet txs.
    Scanning,
    /// Following tip (headers + mempool steady state).
    SteadyState,
}

/// How far sync is (PLAN §4.7 `Sync(SyncProgress)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncProgress {
    /// Current phase.
    pub phase: SyncPhase,
    /// Height reached so far.
    pub height: u32,
    /// The best known target height.
    pub target_height: u32,
    /// Peers contributing.
    pub peers: u32,
    /// Estimated seconds remaining, if meaningful.
    pub eta_secs: Option<u64>,
    /// The failing phase and its user-safe error (P5-FX-017c; never
    /// secrets, AGENTS rule 8) — `None` while no phase is failing.
    pub last_error: Option<String>,
    /// Seconds until the failing phase retries (P5-FX-017c) — `None`
    /// while no phase is failing.
    pub next_retry_secs: Option<u64>,
    /// Fable 016 (D3): `Some(base)` while a scan start sits below the
    /// header store's base — the history below `base` has not been
    /// scanned yet, so this wallet is NOT synced (nothing may report
    /// synced while it is set: the CLI line and the GUI pill say
    /// "incomplete: history below N not scanned yet"). `None` once the
    /// store covers the scan start (the normal case).
    pub uncovered_below: Option<u64>,
}

/// RTM balances (satoshi). The four buckets are disjoint: a coin counts in
/// at most one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balances {
    /// Spent-safe: confirmed (or ChainLocked/IS-locked, per §6.3 semantics).
    pub confirmed_sats: u64,
    /// Seen but not final.
    pub unconfirmed_sats: u64,
    /// Reserved in futures (type-7 lock outputs whose triggers have not
    /// fired). P6-X36: futures only — maturing rewards moved to
    /// [`Self::maturing_sats`], so the locked total before P6-X36 is
    /// `future_locked_sats + maturing_sats`.
    pub future_locked_sats: u64,
    /// P6-X36 (contract change, the owner, 11-26: a new field, and
    /// [`Self::future_locked_sats`] narrowed to futures): maturing rewards —
    /// coinbase coins (mining and smartnode rewards, operator fees) with
    /// fewer than 101 confirmations, the wallet's spend rule
    /// (`rl_wallet::ledger::COINBASE_SPENDABLE_CONFIRMATIONS`). They become
    /// `confirmed_sats` at 101.
    pub maturing_sats: u64,
}

/// One asset balance (spec 06).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetBalance {
    /// The asset id (txid hex of the creating NewAsset tx).
    pub asset_id: String,
    /// Metadata if resolved (name, decimals, unique flag).
    pub meta: Option<AssetMeta>,
    /// Holdings in base units.
    pub balance: i64,
    /// Unique-id ranges held (for unique assets).
    pub unique_ids: Vec<u64>,
}

/// Peer state summary (PLAN §4.7 `PeersChanged`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerSummary {
    /// Peers currently connected.
    pub connected: u32,
    /// Configured outbound slots.
    pub limit: u32,
    /// Distinct /16 subnets among the peers that completed the handshake
    /// on the last header pass (§5.3).
    pub distinct_subnets: u32,
}

/// A user-facing warning (PLAN §4.7 `Warning(CoreWarning)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreWarning {
    /// Fewer than the healthy peer count.
    LowPeers(u32),
    /// Electrum and P2P disagreed on history.
    ElectrumDisagreement(String),
    /// A scan re-fetched a range (peer withholding suspected, §5.8).
    Rescan(String),
    /// Free-text warning (user-safe; never contains secrets).
    Message(String),
    /// A finality phase (SML / sporks / ChainLock) is unavailable (Fable
    /// 017 D2, P5-FX-017b): the required chain — headers → scan → mempool
    /// — still runs, so payments arrive; Instant and ChainLock checks are
    /// off until the chain recovers. Emitted once per outage, not per
    /// retry, and not emitted again after recovery.
    FinalityUnavailable {
        /// The failed phase: `sml`, `sporks` or `chainlock`.
        phase: String,
        /// User-safe failure description (never secrets, AGENTS rule 8).
        error: String,
    },
}

/// The cheap cached snapshot [`Core::snapshot`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// RTM balances.
    pub balances: Balances,
    /// Sync progress.
    pub sync: SyncProgress,
    /// Tip height.
    pub tip_height: u32,
    /// Tip hash.
    pub tip_hash: BlockHash,
    /// Whether the tip is ChainLocked ("Final", §6.3).
    pub tip_chainlocked: bool,
    /// Peer summary.
    pub peers: PeerSummary,
}

// ---------------------------------------------------------------------------
// wallet lifecycle values

/// The wallet's state (P5-FX-001, Fable 001) — the answer to
/// [`Core::wallet_status`]: a read of the runtime slot with no disk or
/// network I/O beyond what `Core::start` already did. Before a `start` (or
/// after a `shutdown`) it is the initial, empty state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalletStatus {
    /// A wallet exists in this data dir (opened at start, or created since).
    pub exists: bool,
    /// The vault is unlocked (the key material is held in memory).
    pub unlocked: bool,
}

/// Request for [`Core::create_wallet`] (BIP39 words are generated here).
#[derive(Clone, Debug)]
pub struct CreateWallet {
    /// Wallet name (one file per name under `wallets/`).
    pub name: String,
    /// Vault password.
    pub password: SecretString,
    /// Optional BIP39 passphrase (mixed case → hardened entropy tweak).
    pub passphrase: Option<SecretString>,
}

/// Source of [`Core::restore_wallet`] (spec 13: words|xpub|dumpwallet|wif;
/// P7 adds the Core `wallet.dat` file).
#[derive(Clone, Debug)]
pub enum RestoreSource {
    /// BIP39 mnemonic words (12–24) plus optional passphrase.
    Mnemonic {
        /// Space-separated words.
        words: String,
        /// Optional BIP39 passphrase.
        passphrase: Option<SecretString>,
    },
    /// An account extended public key (watch-only).
    Xpub(String),
    /// A `dumpwallet` file path (spec 13 format).
    DumpFile(PathBuf),
    /// A Core `wallet.dat` file path (P7-W2) — the BDB file itself is
    /// imported, plain or encrypted.
    ///
    /// `password` is that file's OWN passphrase (the one Core asks for,
    /// `wallet.dat`'s lock) — NOT the new wallet's vault password, which
    /// arrives in [`RestoreWallet::password`]. `None` imports a plain
    /// file; an encrypted file without it is refused with the typed
    /// "it needs a password" before any KDF round runs.
    WalletDat {
        /// The `wallet.dat` path (an `OsStr`; a symlink is refused).
        path: PathBuf,
        /// The file's own passphrase (Core's), if the file is locked.
        password: Option<SecretString>,
    },
    /// A WIF private key (import).
    Wif(String),
}

/// Request for [`Core::restore_wallet`].
#[derive(Clone, Debug)]
pub struct RestoreWallet {
    /// Wallet name.
    pub name: String,
    /// Vault password.
    pub password: SecretString,
    /// Where the keys come from.
    pub source: RestoreSource,
    /// Restore birthday (Unix seconds), written to the wallet's `birthday`
    /// setting before the first scan exactly as B3's importers do — the
    /// scan starts at that time instead of full history (PLAN §6.9).
    /// `None` = full history (rl-cli passes `None`); a negative value
    /// clamps to zero, mirroring the importers. An explicit value takes
    /// precedence over any birthday the dump/WIF importer derived.
    pub birthday: Option<i64>,
}

/// P6-X135: does `source` read as an import source — judged *before* the
/// form clears anything, so a wrong key is refused where it was typed.
/// Runs the SAME parsers the import runs and nothing else (no file, no
/// wallet, no log line): a WIF through the importer's `decode_wif`, an
/// xpub through the same `WatchOnly::from_xpub` call the restore makes
/// (account-level shape, network checked); a dump file path and a
/// `wallet.dat` path carry no parse to judge, so they are `true` — the
/// file itself is what the import reads. Mnemonic words are judged by
/// `check_words` on the restore screen, not here. A decoded key is zeroed
/// before returning; the answer is a bare `bool`, so no key material can
/// escape.
#[must_use]
pub fn import_source_reads(source: &RestoreSource, network: Chain) -> bool {
    let params = Params::for_chain(network);
    match source {
        RestoreSource::Wif(w) => {
            let mut decoded = [0u8; 32];
            let reads = match rl_wallet::import::decode_wif(w, &params) {
                Ok((key, _)) => {
                    decoded = key;
                    true
                }
                Err(_) => false,
            };
            decoded.zeroize();
            reads
        }
        RestoreSource::Xpub(x) => rl_wallet::keys::WatchOnly::from_xpub(
            x,
            crate::wallet_runtime::DEFAULT_ACCOUNT,
            &params,
        )
        .is_ok(),
        RestoreSource::DumpFile(_)
        | RestoreSource::WalletDat { .. }
        | RestoreSource::Mnemonic { .. } => true,
    }
}

/// The single warning a `wallet.dat` restore ALWAYS carries in
/// `WalletInfo.warnings` (P7-W2): the imported wallet and Core's own
/// wallet diverge the moment Core writes to one of its keys. The CLI
/// repeats the same sentence in its `--wallet-dat` help line.
pub const WALLET_DAT_ONE_WALLET_WARNING: &str = "Use only one of the two wallets from now on: coins that Raptoreum Core receives on new keys are not seen here.";

/// The warning line of a wallet-file restore whose file Core had not closed
/// when it was copied (P6-X148).
pub use rl_wallet::import::COPIED_WHILE_OPEN as WALLET_DAT_COPIED_OPEN_WARNING;

/// Info returned by create/restore. `words` is returned **once** (PLAN §4.7)
/// — the UI must show it for backup and never store it again.
#[derive(Clone, Debug)]
pub struct WalletInfo {
    /// The wallet name.
    pub name: String,
    /// Unix creation time (seconds).
    pub created_at: i64,
    /// The BIP39 words, exactly once, on creation only (`None` on restore).
    pub words: Option<Vec<String>>,
    /// The default account's xpub (watch-only shareability).
    pub xpub: Option<String>,
    /// Restore warning lines (dumpwallet and `wallet.dat` sources): the
    /// accounts Core reported missing ("Core reported account N missing"),
    /// the P2SH script lines this wallet version cannot restore ("N P2SH
    /// scripts not restored (v0 has no P2SH)"), and — for a `wallet.dat`
    /// restore, always — [`WALLET_DAT_ONE_WALLET_WARNING`]. Empty on create
    /// and on the mnemonic / xpub / WIF restore sources.
    ///
    /// Contract change (card P3-H10, decision 2, verified): B3's
    /// `ImportResult.warnings` reaches the CLI result through this field
    /// (same pattern as the P3-B4-1 TxStatus contract change).
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// query values

/// One receiving address (P6-V11, Fable 015): a row of
/// [`Core::receive_addresses`] — the external chain only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveAddress {
    /// The address.
    pub address: Address,
    /// Its derivation index on the external chain.
    pub index: u32,
    /// Its own-address label (the book's `own` half), if any.
    pub label: Option<String>,
    /// Ever received (a `utxos` row exists, spent or not) — the same test
    /// the 20-unused brake uses.
    pub used: bool,
    /// The number of transactions that paid it (conflicted / dropped ones
    /// and asset coins left out).
    pub payments: u32,
    /// The RTM it has received in total, in sats (same exclusions).
    pub received_sats: u64,
    /// Unix time of the latest transaction that paid it.
    pub last_used: Option<i64>,
}

/// Where this wallet's NEW addresses come from ([`Core::address_source`],
/// P6-X74; contract change, additive). Read before "New address": a wallet
/// made from imported keys only has no chain to derive from, and a wallet
/// that holds imported keys beside its own chain warns once that new
/// addresses are not the imported key's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressSource {
    /// The wallet has its own key chain (an account xpub row: created,
    /// restored from words or an xpub, or a dumpwallet file's HD section),
    /// so "New address" derives fresh addresses from it. `false` = imported
    /// keys only: "New address" can only hand back an imported address.
    pub hd_chain: bool,
    /// The wallet holds imported private keys (a WIF import, a dumpwallet
    /// file's key lines, or `rl-cli import`).
    pub imported_keys: bool,
    /// The wallet holds recovery words (read while unlocked: its keychain
    /// is loaded; `false` while locked or for an xpub/WIF wallet).
    pub words: bool,
    /// The imported-key warning was acknowledged in this wallet (it is
    /// recorded in the wallet's own file by
    /// [`Core::acknowledge_imported_key_warning`]).
    pub imported_warning_seen: bool,
}

/// The activity direction filter (Fable 020 item 1): the sign of
/// [`TxSummary::net_sats`], the same rule the GUI's Received/Sent chips use
/// today — but applied by Core so a tab reaches rows beyond the loaded pages
/// (the old client-side filter only saw what happened to be loaded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Rows with `net_sats > 0` (we received RTM).
    Received,
    /// Rows with `net_sats < 0` (we sent RTM).
    Sent,
}

/// Filter for [`Core::history`].
#[derive(Clone, Debug, Default)]
pub struct HistoryQuery {
    /// Inclusive start timestamp (Unix seconds).
    pub from: Option<i64>,
    /// Inclusive end timestamp (Unix seconds).
    pub to: Option<i64>,
    /// Label search (Fable 020 item 2): a case-insensitive SUBSTRING — a row
    /// matches when its label, lowercased, contains this needle (lowercased).
    /// Field name kept from the exact-match era; the semantics changed.
    pub label: Option<String>,
    /// One asset (`Some`) or the base-RTM view (`None`): every tx that
    /// moves RTM, including an asset tx's RTM fee and change.
    pub asset_id: Option<String>,
    /// The activity direction (Fable 020 item 1): the sign of `net_sats`,
    /// the GUI's Received/Sent rule. `None` keeps both directions.
    pub direction: Option<Direction>,
    /// The Futures chip (Fable 020 item 1): keep only rows whose txid has an
    /// unspent future-locked utxo — exactly the set [`Core::futures`] lists.
    pub futures_only: bool,
    /// The Futures page's history (P6-X130): keep exactly the wallet's
    /// transactions that ARE futures — transaction type 7 (the version
    /// field's upper 16 bits; bytes 3-4 of `transactions.raw`,
    /// `x'0700'`). A row without `raw` (a legacy NULL) is kept only when it
    /// is in the [`Self::futures_only`] keep-set of today.
    pub futures_history: bool,
    /// The kinds of transaction to keep (P6-X142; every kind by default).
    pub kinds: TxKinds,
    /// Keyset cursor (Fable 020 item 3): the `(time, txid)` of the last row
    /// of the previous page. Keep only rows strictly after it in the existing
    /// order (time DESC, txid DESC) — exclusive, so pages never overlap and a
    /// run of equal timestamps can't stall paging.
    pub before: Option<(i64, Txid)>,
    /// Cap on returned rows.
    pub limit: Option<u32>,
}

/// Confirmation status of a wallet tx (UI wording per §6.3: "Instant" for
/// IS-locked, "Final" for ChainLocked).
///
/// Contract change (card P3-B4-1, approved decision 1): the three ledger
/// states of §6.3 the frozen shape had dropped are back — `Unverified`,
/// `Conflicted`, `Dropped`. `Unconfirmed` is the ledger's `Pending`;
/// `Final` follows §5.13 (PoW-confirmed past the finality depth, or
/// live-chainlocked). `crate::queries` holds the single ledger → api
/// mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxStatus {
    /// Never seen by a peer; only the wallet's own draft/echo.
    Unverified,
    /// "Pending" (§6.3): seen by the wallet but not yet mined.
    Unconfirmed,
    /// InstantSend-locked (`isdlock` verified).
    Instant,
    /// Mined with a merkle proof.
    Confirmed,
    /// ChainLocked (irreversible), or PoW-final per §5.13.
    Final,
    /// Conflicted with another tx spending the same coin.
    Conflicted,
    /// Dropped from the mempool (stale).
    Dropped,
}

/// The issue kind of a tx's raw bytes (P6-AS8, asset-create spec §3.4/§4):
/// an asset create (type 8) or a mint (type 10) — the activity rows read
/// "Created asset X" / "Minted X" instead of a plain send to self. Filled
/// from the raw bytes the same way [`TxSummary::consolidation`] is; every
/// other tx (and a payload that does not decode) is `None` — the row stays
/// as it read before, never a panic on chain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueKind {
    /// An asset create (raw `03 00 08 00`: version 3, type 8): the new
    /// asset's name, from the decoded `NewAssetTx` payload.
    Created {
        /// The created asset's name (UTF-8, from the payload).
        name: String,
    },
    /// A mint (raw `03 00 0a 00`: version 3, type 10): the minted asset's
    /// id (the creating txid's hex), from the decoded `MintAssetTx` payload.
    Minted {
        /// The minted asset's id.
        asset_id: String,
        /// The minted base units: the first output that moves this asset.
        amount: Option<i64>,
    },
}

/// The reward kind a COINBASE (tx type 5) pays this wallet (P6-X111): its
/// outputs that pay a known address of ours are classified with
/// [`rl_wallet::smartnode::reward::classify_reward`] at the tx's height —
/// with no known nodes in v1 (an empty `NodeSet`, so `SmartnodeLikely`
/// reads as a smartnode reward and everything else as the miner's own
/// output). A LABEL only: balance, maturity and coin selection never read
/// it. The GUI's row badge reads "Mined" for `Mined` and `MinedAndNode`,
/// "Node reward" for `Node`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewardTag {
    /// A paying output is the miner's own (the coinbase's big output).
    Mined,
    /// A paying output sits in the smartnode window (at least the 20 %
    /// share of the block subsidy at that height, under the miner's share).
    Node,
    /// One paying output of each kind: the wallet's miner output and a
    /// smartnode-window output.
    MinedAndNode,
}

/// What a transaction is (P6-X142, the Activity filter), read from its own
/// bytes: transaction type 7 is a future; an asset create, update or mint
/// (types 8 to 10) and any transaction with an asset output is an asset
/// one; everything else, a row without bytes included, is plain RTM. Later
/// spends of a matured future are plain RTM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TxKind {
    /// A plain RTM transaction.
    #[default]
    Rtm,
    /// A future.
    Future,
    /// An asset transaction (its RTM fee and change included).
    Asset,
}

/// A choice of [`TxKind`]s: which ones a [`HistoryQuery`] keeps, or which
/// ones the wallet has ([`Core::history_kinds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxKinds {
    /// [`TxKind::Rtm`].
    pub rtm: bool,
    /// [`TxKind::Future`].
    pub futures: bool,
    /// [`TxKind::Asset`].
    pub assets: bool,
}

impl TxKinds {
    /// Every kind.
    pub const ALL: Self = Self {
        rtm: true,
        futures: true,
        assets: true,
    };

    /// Whether `kind` is one of them.
    #[must_use]
    pub const fn has(self, kind: TxKind) -> bool {
        match kind {
            TxKind::Rtm => self.rtm,
            TxKind::Future => self.futures,
            TxKind::Asset => self.assets,
        }
    }
}

impl Default for TxKinds {
    fn default() -> Self {
        Self::ALL
    }
}

/// One row of history (PLAN §4.7 `TxChanged(TxSummary)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxSummary {
    /// The txid.
    pub txid: Txid,
    /// Mining height (`None` = unconfirmed).
    pub height: Option<u32>,
    /// Timestamp (Unix seconds; mined time or first-seen time).
    pub timestamp: i64,
    /// Confirmation status.
    pub status: TxStatus,
    /// Net RTM for us in satoshi (+ received / − spent).
    pub net_sats: i64,
    /// User label, if any.
    pub label: Option<String>,
    /// A verified InstantSend lock was recorded for this tx (the ledger's
    /// `transactions.instant_locked`, P6-BADGE-1). It is a fact, not a
    /// state: it stays `true` once the tx is mined (`Confirmed`/`Final`)
    /// and after a restart, so history can tell a locked payment — which
    /// Activity shows "Confirmed" from its first block (PLAN §6.3) — from
    /// an unlocked one.
    pub instant_locked: bool,
    /// The transaction has an input consolidation's shape (P6-V27,
    /// consolidation spec §3.4): type 0, at least two inputs, every one a
    /// coin of this wallet, and exactly one output, paying this wallet.
    /// Read from the transaction itself, so it survives restarts and
    /// restores; it also names a sweep or a hand-made self-combine, which
    /// is accurate. A 1-input self-send is not one. Activity titles such a
    /// row "Input consolidation".
    pub consolidation: bool,
    /// The issue kind (P6-AS8, asset-create spec §4): an asset create
    /// (type 8) or a mint (type 10) decoded from the tx's raw bytes, filled
    /// the same way [`Self::consolidation`] is; `None` for every other tx
    /// and for a payload that does not decode (the row stays as today).
    /// Activity titles such a row "Created asset X" / "Minted X"; the tx
    /// detail's kind line shows the same words.
    pub issue: Option<IssueKind>,
    /// The reward tag (P6-X111): a coinbase (tx type 5) that pays this
    /// wallet at a known height — filled the same way
    /// [`Self::consolidation`] and [`Self::issue`] are (the same raw bytes,
    /// no second decode). `None` for every other tx, for a coinbase with no
    /// height (unconfirmed) and for a coinbase none of whose outputs pay
    /// this wallet.
    pub reward: Option<RewardTag>,
    /// What the transaction is (P6-X142), from the same raw bytes.
    pub kind: TxKind,
}

/// A script view inside [`TxDetail`] (input or output side).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptView {
    /// The script bytes (input `scriptSig` / output `scriptPubKey`).
    pub script: Vec<u8>,
    /// The decoded address, if the script decodes to one.
    pub address: Option<Address>,
    /// Value in satoshi (inputs: best known from the spent tx).
    pub value_sats: Option<u64>,
    /// Whether the payee/script belongs to this wallet.
    pub is_ours: bool,
    /// Asset transfer data (spec 06): an output that carries it, and (P6-X23)
    /// an input spending one of this wallet's asset coins (read from that
    /// coin's script). A foreign input's is unknown (`None`).
    pub asset: Option<AssetTransfer>,
}

/// Detail for one tx (PLAN §4.7 `tx_detail`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxDetail {
    /// The summary row.
    pub summary: TxSummary,
    /// Inputs in order (each `ScriptView` is the consumed outpoint's script).
    pub inputs: Vec<ScriptView>,
    /// Outputs in order.
    pub outputs: Vec<ScriptView>,
    /// Miner fee, if computable (inputs known).
    pub miner_fee_sats: Option<u64>,
    /// Special fee (asset create/mint, whole RTM → satoshi), when every
    /// input is ours. It is not part of `miner_fee_sats`.
    pub special_fee_sats: Option<u64>,
}

/// Which side of a future this wallet sits on (P6-FUT-1 contract change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FutureDirection {
    /// Our locked coin: the future's lock output pays one of our own
    /// addresses (a future we received, or sent to ourselves).
    Incoming,
    /// Locked FOR someone else: the future's lock output pays an address
    /// we do not own — we paid the special fee to lock funds for another
    /// person (the recipient in [`FutureLock::recipient`]). Such rows are
    /// never `spendable` by this wallet.
    Outgoing,
}

/// A future lock row (spec 05 / §6.7 countdown data).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FutureLock {
    /// The future's txid.
    pub txid: Txid,
    /// The locked amount in satoshi.
    pub amount_sats: u64,
    /// Block-count maturity trigger (`None` = disabled).
    pub maturity: Option<i32>,
    /// Seconds lock-time trigger (`None` = disabled).
    pub lock_time: Option<i32>,
    /// Height the future tx confirmed at.
    pub confirmed_height: Option<u32>,
    /// Time the future tx confirmed at (Unix seconds).
    pub confirmed_time: Option<i64>,
    /// Whether either trigger has fired at current tip. Always `false`
    /// for an [`FutureDirection::Outgoing`] row — the coin belongs to the
    /// recipient, so it is never spendable by this wallet.
    pub spendable: bool,
    /// Which side this wallet is on (P6-FUT-1): our own locked coin
    /// (`Incoming`, as before) or a future we sent for another address
    /// (`Outgoing`).
    pub direction: FutureDirection,
    /// The recipient address (display form) of an
    /// [`FutureDirection::Outgoing`] row; `None` for
    /// [`FutureDirection::Incoming`] (the coin pays one of our own
    /// addresses — the row's utxo says which, and is not repeated here).
    pub recipient: Option<String>,
}

// ---------------------------------------------------------------------------
// spending values (build → review → confirm)

/// The long-lock tier a future request is allowed to reach (P4F-1).
///
/// Core's `lockTime`/`maturity` are i32 DURATIONS counted from the
/// confirming block's time (`tx_verify.cpp:109-111`), so a typo'd huge
/// value locks the coins for decades. `draft_send` therefore refuses a
/// trigger beyond one year unless the request carries the matching tier:
/// over one year needs at least `OverOneYear`, over ten years
/// `OverTenYears`. The tiers stack (the ten-year tier implies the
/// one-year tier — see `LongLockOverride: Ord`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum LongLockOverride {
    /// (default) every trigger must fit within one year
    /// (31 536 000 s / 262 800 blocks at the 2-minute target).
    #[default]
    None,
    /// Triggers up to ten years (315 360 000 s / 2 628 000 blocks) are
    /// allowed.
    OverOneYear,
    /// Triggers up to the i32 maximum are allowed.
    OverTenYears,
}

/// Fee/trigger parameters for an optional future in a send (§6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FutureParams {
    /// Block-count maturity trigger (`None` disables).
    pub maturity: Option<i32>,
    /// Seconds lock-time trigger (`None` disables).
    pub lock_time: Option<i32>,
    /// Long-lock tier for triggers beyond a year (P4F-1): `None` keeps
    /// the one-year ceiling; over one year needs at least `OverOneYear`,
    /// over ten years `OverTenYears`.
    pub long_lock: LongLockOverride,
    /// Allow the destination to update the future.
    pub updatable_by_destination: bool,
}

/// The amount of a [`Core::draft_send`] request (P5-C1-2 decision 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendAmount {
    /// A fixed amount in satoshi.
    Sats(u64),
    /// Spend every spendable RTM coin into one output, no change: the
    /// miner fee is sized like `sweep`'s one-output path and the
    /// [`Draft`] shows the resulting amount (Fable 048 — Core sizes Max).
    Max,
    /// A fee-included fixed total (P6-M4b, the owner, 11-21): the value is
    /// the TOTAL sent — payment plus miner fee — and the fee comes out of
    /// the recipient's output, so the recipient gets `value − fee` and the
    /// round number is what leaves the wallet (the ledger stays clean for
    /// human eyes). Selection covers the value, not `value + fee`; the fee
    /// is sized for the final transaction (one or two outputs) and taken
    /// from the recipient output. Change works as usual (`inputs − value`).
    /// A recipient share below dust (546 sats P2PKH) is a typed error, as
    /// are future wrappers (the futures special fee would sit on top of
    /// the total); asset sends have no amount variant at all, so they
    /// cannot carry it. For such a draft the recipient output plus
    /// [`Draft::miner_fee_sats`] is the total sent (the draft also carries
    /// a warning line reporting recipient share, fee and total).
    FeeIncluded(u64),
}

/// Request for [`Core::draft_send`] (RTM, optional future wrapper).
#[derive(Clone, Debug)]
pub struct SendRequest {
    /// Destination address.
    pub to: Address,
    /// The amount: a fixed `Sats` value, or `Max` (spend everything).
    pub amount: SendAmount,
    /// Label to attach to the destination.
    pub label: Option<String>,
    /// Custom fee rate (satoshi/vB); `None` = wallet default.
    pub fee_rate_sats_per_vb: Option<u32>,
    /// Wrap the payment in a future when set.
    pub future: Option<FutureParams>,
}

/// Who owns a new asset (asset-create spec Q5): the owner key signs every
/// mint, so it must be a key this wallet holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerChoice {
    /// One of this wallet's own addresses ([`Core::asset_owner_choices`]):
    /// a receive address or an imported key's address.
    Address(String),
    /// The next unused receive address, labelled `Owner of NAME` once the
    /// create is out (HD wallets only).
    New,
}

/// Where each mint's units go (asset-create spec table 1.1
/// `targetAddress`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetChoice {
    /// The owner address.
    SameAsOwner,
    /// Any P2PKH address of this network, in the wallet or outside it
    /// ([`AssetCreateDraft::target_in_wallet`] says which).
    Address(String),
}

/// Request for [`Core::draft_asset_create`] (asset-create spec 1.4, card
/// A4). The fee is never part of it: Core reads it from spork 22.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetCreateRequest {
    /// Root name: 3-128 of `A-Z 0-9 . _`, not reserved.
    pub name: String,
    /// Decimal places, 0-8.
    pub decimals: u8,
    /// Whole units each mint issues, 1 to 21,000,000,000.
    pub amount_per_mint: u64,
    /// How many mints, 1-65535.
    pub max_mints: u32,
    /// Whether the owner may update the asset later.
    pub updatable: bool,
    /// IPFS hash (at most 128 bytes), empty for none.
    pub reference_hash: String,
    /// The owner.
    pub owner: OwnerChoice,
    /// The mint target.
    pub target: TargetChoice,
}

/// A create draft for the review sheet ([`Core::draft_asset_create`]):
/// the frozen [`Draft`] (inputs, the one RTM change output, the miner fee
/// and `special_fee_sats` = fee × COIN; `inputs − outputs = miner fee +
/// special fee` to the satoshi) plus the asset's own lines. Confirm it with
/// [`Core::confirm`] or [`Core::confirm_unlocked`] by `draft.id`.
#[derive(Clone, Debug)]
pub struct AssetCreateDraft {
    /// The transaction draft.
    pub draft: Draft,
    /// The asset name.
    pub name: String,
    /// Decimal places.
    pub decimals: u8,
    /// Whole units per mint.
    pub amount_per_mint: u64,
    /// Number of mints.
    pub max_mints: u16,
    /// Updatable by the owner.
    pub updatable: bool,
    /// IPFS hash (empty for none).
    pub reference_hash: String,
    /// The owner address.
    pub owner: Address,
    /// The owner address's own label, if it has one.
    pub owner_label: Option<String>,
    /// The owner is an imported key (the sheet says so: its backup is the
    /// key, not the recovery words).
    pub owner_imported: bool,
    /// The mint target.
    pub target: Address,
    /// Whether this wallet holds the target's key (Core decides).
    pub target_in_wallet: bool,
    /// The spork-22 asset fee in whole RTM, as gated.
    pub fee_rtm: u32,
}

/// One row of the owner picker ([`Core::asset_owner_choices`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetOwnerChoice {
    /// The address.
    pub address: Address,
    /// `Your first address` for the first row, else its own label.
    pub label: Option<String>,
    /// The first row: receive index 0 (a wallet of imported keys only: its
    /// first imported address).
    pub first: bool,
    /// An imported key's address.
    pub imported: bool,
}

/// One asset this wallet owns ([`Core::owned_assets`], asset-create spec
/// 3.4): a plain root asset whose creating tx is in this wallet's ledger
/// and whose owner key the wallet can sign with. Minted supply =
/// `mints_confirmed × amount_per_mint`; maximum = `max_mints ×
/// amount_per_mint` (whole units).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedAsset {
    /// The asset id: the creating txid in display hex.
    pub asset_id: String,
    /// The asset name.
    pub name: String,
    /// Decimal places.
    pub decimals: u8,
    /// Updatable by the owner.
    pub updatable: bool,
    /// Whole units per mint.
    pub amount_per_mint: u64,
    /// Number of mints the asset allows.
    pub max_mints: u16,
    /// Mints in a block.
    pub mints_confirmed: u32,
    /// A mint of ours not in a block yet (Mint stays off until it is).
    pub mint_pending: bool,
    /// The creating tx is in a block (Mint stays off until it is).
    pub created_confirmed: bool,
    /// IPFS hash (empty for none).
    pub reference_hash: String,
    /// The owner address (signs every mint).
    pub owner: Address,
    /// The mint target (every mint pays it).
    pub target: Address,
}

/// A mint draft for the review sheet ([`Core::draft_asset_mint`]): the
/// frozen [`Draft`] (inputs; output 0 the asset output of exactly
/// `amount_per_mint` to the target, output 1 the RTM change; the miner fee
/// and `special_fee_sats` = fee × COIN; `inputs − outputs = miner fee +
/// special fee` to the satoshi) plus the mint's own lines. Confirm it with
/// [`Core::confirm`] or [`Core::confirm_unlocked`] by `draft.id`.
#[derive(Clone, Debug)]
pub struct AssetMintDraft {
    /// The transaction draft.
    pub draft: Draft,
    /// The asset id.
    pub asset_id: String,
    /// The asset name.
    pub name: String,
    /// Decimal places.
    pub decimals: u8,
    /// Whole units this mint issues.
    pub amount_per_mint: u64,
    /// This mint's number (`Mint {mint_number} of {max_mints}`).
    pub mint_number: u32,
    /// Number of mints the asset allows.
    pub max_mints: u16,
    /// The owner address (its key signs the mint).
    pub owner: Address,
    /// The owner address's own label, if it has one.
    pub owner_label: Option<String>,
    /// The owner is an imported key.
    pub owner_imported: bool,
    /// The mint target, from the creating tx (never the caller's).
    pub target: Address,
    /// Whether this wallet holds the target's key.
    pub target_in_wallet: bool,
    /// The spork-22 asset fee in whole RTM, as gated.
    pub fee_rtm: u32,
}

/// Request for [`Core::draft_asset_send`] (spec 06).
#[derive(Clone, Debug)]
pub struct AssetSendRequest {
    /// Destination address.
    pub to: Address,
    /// The asset id (txid hex of the creating NewAsset tx).
    pub asset_id: String,
    /// Amount in base units (unique assets: number of ids).
    pub amount: i64,
    /// Which unique ids to send (must be held; empty for non-unique).
    pub unique_ids: Vec<u64>,
    /// Custom fee rate (satoshi/vB); `None` = wallet default.
    pub fee_rate_sats_per_vb: Option<u32>,
}

/// A built-but-unbroadcast spend (PLAN §4.7: inputs, outputs, `miner_fee`,
/// `special_fee`, size, warnings; nothing is broadcast without
/// [`Core::confirm`]).
#[derive(Clone, Debug)]
pub struct Draft {
    /// Opaque id used by [`Core::confirm`].
    pub id: DraftId,
    /// The inputs that will be spent.
    pub inputs: Vec<ScriptView>,
    /// The outputs that will be created.
    pub outputs: Vec<ScriptView>,
    /// Miner fee in satoshi.
    pub miner_fee_sats: u64,
    /// Special fee in satoshi (futures/assets), when applicable.
    pub special_fee_sats: Option<u64>,
    /// Serialized size in bytes (fee sanity).
    pub size_bytes: u32,
    /// User-facing warnings (e.g. "dust output", "high fee").
    pub warnings: Vec<String>,
    /// The index into [`Self::outputs`] of the RTM change output
    /// (P5-FX-008): `None` when the draft has no change output. The GUI
    /// renders that row as "Change — back to your wallet" and EXCLUDES it
    /// from "total leaving your wallet" — it never infers change from the
    /// output's position. A payment to one of the wallet's own addresses
    /// (`is_ours` without being this index) is rendered "To your own
    /// wallet" instead.
    pub change_index: Option<usize>,
    /// The index into [`Self::outputs`] of the ASSET change output
    /// (P5-FX-008, asset drafts only): `None` when absent. An asset draft
    /// can carry BOTH an asset change and an RTM change (one fresh
    /// internal address each sits on) — both rows render as change.
    pub asset_change_index: Option<usize>,
}

/// Opaque handle to a [`Draft`] awaiting confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DraftId(pub u64);

// ---------------------------------------------------------------------------
// input consolidation (P6-V24a, finding 039; consolidation spec §2) —
// additive contract change (PLAN §4.7)

/// Opaque handle to a [`ConsolidationPlan`] awaiting confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlanId(pub u64);

/// Opaque handle to a confirmed input consolidation run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId(pub u64);

/// One round of a plan: independent transactions sent together. A later
/// round spends the earlier round's outputs, so it can only be sent once
/// they are in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsolidationRound {
    /// Transactions in the round.
    pub txs: u32,
    /// Inputs over the round's transactions.
    pub inputs: u32,
    /// The round's miner fees in satoshi.
    pub fee_sats: u64,
}

/// Why a plan has nothing to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsolidationEmpty {
    /// No coin under the threshold is worth combining.
    NoCoins,
    /// Exactly one: nothing to combine it with.
    OneCoin,
}

/// What [`Core::plan_consolidation`] would do. Nothing is signed or sent;
/// a non-empty plan is the one pending plan until it is confirmed, replaced
/// by a newer plan, expires (the draft TTL), or the wallet locks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationPlan {
    /// The handle to confirm; `None` exactly when `rounds` is empty
    /// (nothing was stored).
    pub id: Option<PlanId>,
    /// Coins strictly below this many satoshi were candidates.
    pub threshold_sats: u64,
    /// Where every transaction of every round pays (one of this wallet's
    /// own addresses).
    pub destination: Address,
    /// The destination's own label, if it has one.
    pub destination_label: Option<String>,
    /// The fee rate every transaction pays, resolved (request, else the
    /// wallet setting, else the default preset).
    pub fee_rate_sats_per_vb: u32,
    /// Wallet coins the plan combines (round 1's inputs).
    pub coins: u32,
    /// Their total value in satoshi.
    pub total_in_sats: u64,
    /// The miner fees of every round of the plan in satoshi. P6-X44: a run
    /// sends round 1 only, so THIS run's fee (all that leaves the wallet
    /// now) is `rounds[0].fee_sats`; the later rounds' fees are paid by
    /// later runs, estimated at today's rate.
    pub total_fee_sats: u64,
    /// The rounds in sending order; empty when there is nothing to do.
    /// P6-X44: a confirm signs and sends `rounds[0]` only; the later rounds
    /// say what later runs will do.
    pub rounds: Vec<ConsolidationRound>,
    /// Outputs no later round spends: the coins the wallet holds from the
    /// plan once every round is in, after the later runs (P6-X44). THIS run
    /// makes `rounds[0].txs` outputs, one per transaction.
    pub result_coins: u32,
    /// Coins under the threshold left out because they cost at least their
    /// own value to spend at this rate.
    pub skipped_uneconomic: u32,
    /// Coins under the threshold that are not confirmed yet: spendable ones
    /// (`Pending` own change, `Instant`), and P6-X44 C3 every other unspent
    /// `Pending` coin of the wallet — a run's own new outputs among them —
    /// which joins a plan once it is in a block.
    pub skipped_unconfirmed: u32,
    /// Coins under the threshold past this run's cap (100 transactions in
    /// round 1): the smallest ones, for a later run.
    pub left_for_next_run: u32,
    /// Coins still under the threshold after the last round (at most one in
    /// a normal plan).
    pub remaining_under_threshold: u32,
    /// Set exactly when `rounds` is empty.
    pub empty: Option<ConsolidationEmpty>,
}

impl ConsolidationPlan {
    /// Whether the run-again warning applies after a run of this plan that
    /// sent at least one transaction (the GUI and the CLI ask this; P6-X44,
    /// P6-X47b). The plan has later rounds, or (P6-X61 C1) the inputs a
    /// next run could combine once this run's transactions confirm — the
    /// unconfirmed coins worth moving (`skipped_unconfirmed`; a coin too
    /// small to move counts as uneconomic) plus this run's outputs still
    /// under the threshold (`remaining_under_threshold`: at most one in a
    /// one-round plan) — number two or more. A lone unconfirmed coin, or
    /// unconfirmed dust, is not worth another run. The coins past the cap
    /// (`left_for_next_run`) are confirmed and need no wait: the end says
    /// so on its own (C2).
    #[must_use]
    pub fn run_again_after(&self) -> bool {
        self.rounds.len() > 1
            || (self.skipped_unconfirmed > 0
                && self
                    .skipped_unconfirmed
                    .saturating_add(self.remaining_under_threshold)
                    >= 2)
    }
}

/// Where one transaction of a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsolidationTxState {
    /// Signed and waiting to be sent.
    Queued,
    /// Sent; not in a block yet.
    Sent,
    /// In a block.
    Confirmed,
    /// Sent but still not in a block after 30 minutes (it stays an
    /// ordinary pending transaction).
    TimedOut,
    /// The network refused it.
    NotAccepted,
    /// Never sent (stopped, or a transaction it depends on failed).
    NotSent,
}

/// One signed transaction of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationTx {
    /// Its round, from 1.
    pub round: u32,
    /// Its id.
    pub txid: Txid,
    /// Its input count.
    pub inputs: u32,
    /// Its miner fee in satoshi.
    pub fee_sats: u64,
    /// Where it stands.
    pub state: ConsolidationTxState,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsolidationEnd {
    /// Every transaction was sent.
    Completed,
    /// The user stopped it; unsent transactions were dropped.
    Stopped,
    /// Some transactions were sent, some not.
    Partial,
    /// None was sent.
    Failed,
}

/// A run's progress: the payload of [`Event::Consolidation`], emitted on
/// every state change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsolidationProgress {
    /// The run.
    pub run: RunId,
    /// The round being sent or waited for, from 1.
    pub round: u32,
    /// Rounds in the run.
    pub rounds: u32,
    /// Transactions in the run.
    pub total: u32,
    /// Sent so far (including those since confirmed or timed out).
    pub sent: u32,
    /// In a block.
    pub confirmed: u32,
    /// Refused by the network.
    pub not_accepted: u32,
    /// Never sent.
    pub not_sent: u32,
    /// Wallet coins (round-1 inputs) of the sent transactions.
    pub coins_combined: u32,
    /// Wallet coins (round-1 inputs) of the transactions that were not.
    pub coins_unchanged: u32,
    /// While waiting for a block: when the next one is expected (unix
    /// seconds, an estimate from the 2-minute block time).
    pub next_block_eta_unix: Option<i64>,
    /// Set once the run has ended.
    pub end: Option<ConsolidationEnd>,
    /// A refusal looked like "fee too low": offer to plan again at a higher
    /// rate.
    pub fee_too_low: bool,
}

/// The running or the last run ([`Core::consolidation_status`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationStatus {
    /// The counts.
    pub progress: ConsolidationProgress,
    /// Every transaction, in sending order (round by round).
    pub txs: Vec<ConsolidationTx>,
    /// The last refusal or failure, as the network or the transport said it.
    pub last_reason: Option<String>,
}

/// P6-X88 (contract change, card brief): one smartnode collateral coin of
/// the wallet ([`Core::collateral_coins`]): unspent, mined, not a coinbase,
/// not an asset, and exactly the payable collateral (1,800,000 RTM on
/// mainnet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollateralCoin {
    /// The coin.
    pub outpoint: OutPoint,
    /// The wallet address holding it.
    pub address: String,
    /// Its value in satoshi.
    pub amount_sats: u64,
    /// No send path selects it while `true` (the default).
    pub locked: bool,
}

/// Wallet settings persisted per wallet (PLAN §4.7 `set_settings`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Default fee rate in satoshi/vB (`None` = network-fee heuristic).
    pub fee_rate_sats_per_vb: Option<u32>,
    /// Paranoia: verify every header with GhostRider (§5.5).
    pub paranoid: bool,
    /// Outbound service toggles (PLAN §6.10) — P4-B4-1 contract change.
    pub services: ServicesSettings,
}

// ---------------------------------------------------------------------------
// the event stream

/// The event stream [`Core::subscribe`] hands out (PLAN §4.7 verbatim set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Sync advanced (phase, height, target, peers, eta).
    Sync(SyncProgress),
    /// A new tip appeared.
    Tip {
        /// The new height.
        height: u32,
        /// The new block hash.
        hash: BlockHash,
        /// Whether this tip carries a verified ChainLock.
        chainlocked: bool,
        /// Whether the header pass (startup) or steady round (pump) that
        /// reported this tip was agreed by the connected peers
        /// (P5-FX-028a-F1). An unagreed tip pauses Final by depth
        /// (P3-H4); `sync --json` reports it as `tip_agreed: false`.
        agreed: bool,
    },
    /// A wallet tx appeared or changed state.
    TxChanged(TxSummary),
    /// Balances moved.
    BalanceChanged(Balances),
    /// Peer count/state changed.
    PeersChanged(PeerSummary),
    /// A warning the UI should surface.
    Warning(CoreWarning),
    /// An input consolidation run changed state (P6-V24a, finding 039).
    Consolidation(ConsolidationProgress),
}

// ---------------------------------------------------------------------------
// Core

/// The outcome of one asset-preview request (`Core::asset_preview`,
/// PLAN §6.10; P4-B4-2 decision 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewResult {
    /// Previews are switched off (`ipfs_previews == off`) — nothing was
    /// fetched, no network touched.
    Disabled,
    /// Previews are in `ask` mode: the caller shows the first-open
    /// consent pop-up (the GUI, P5-A4; the CLI prints how to turn
    /// previews on) before any fetch. Nothing was fetched.
    NeedsConsent,
    /// A validated preview (raster only, ≤ 2 MiB, ≤ 2048 px per side).
    Image(PreviewImage),
}

/// The wallet runtime (PLAN §4.7). Owns the tokio runtime and every service;
/// CLI/GUI hold at most one instance.
pub struct Core {
    /// SOCKS5 proxy from [`CoreConfig`] — service traffic honours it
    /// (PLAN §5.3; P4-B4-2).
    socks5: Option<String>,
    /// Non-default service endpoints — the `start_with_endpoints` test
    /// seam points the mock server at a local listener; production
    /// always stays `None` (the default consts apply).
    endpoints: Option<rl_services::Endpoints>,
    /// The lazily-built outbound service client (PLAN §6.10; P4-B4-2):
    /// built on first use with the wallet's persisted settings, rebuilt
    /// only when they change (the 5-min / 24 h caches live in it).
    /// `tokio` mutex: the guard is held across the fetch `.await`.
    services: tokio::sync::Mutex<Option<rl_services::ServiceClient>>,
    /* runtime, services — internal; frozen surface only */
    _private: (),
}

/// A frozen coin on the wallet's Dust list (P6-X81).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DustCoin {
    pub txid: Txid,
    pub vout: u32,
    /// The display address of the output.
    pub address: String,
    pub amount_sat: u64,
    /// The ledger status, mapped the way history rows map it
    /// (`Pending` reads `Unconfirmed`).
    pub status: TxStatus,
}

impl Core {
    /// Start the runtime: load config, open chain/wallet DBs, spawn peers.
    /// Returns once the first sync state is published (cached balances are
    /// available immediately, PLAN §5.2).
    pub fn start(cfg: CoreConfig) -> Result<Core, CoreError> {
        let socks5 = cfg.socks5.clone();
        crate::core::start(cfg)?;
        Ok(Core {
            socks5,
            endpoints: None,
            services: tokio::sync::Mutex::new(None),
            _private: (),
        })
    }

    /// Test seam: like [`Self::start`], but the service client is built
    /// against `endpoints` (the local mock server) instead of the
    /// production consts.
    #[cfg(test)]
    pub(crate) fn start_with_endpoints(
        cfg: CoreConfig,
        endpoints: rl_services::Endpoints,
    ) -> Result<Core, CoreError> {
        let socks5 = cfg.socks5.clone();
        crate::core::start(cfg)?;
        Ok(Core {
            socks5,
            endpoints: Some(endpoints),
            services: tokio::sync::Mutex::new(None),
            _private: (),
        })
    }

    /// Stop cleanly (flush DBs, close peers). Consumes the runtime.
    pub async fn shutdown(self) {
        crate::core::shutdown();
    }

    /// A receiver on the broadcast event stream.
    ///
    /// Row 492 (P3-B4-3): the runtime emits `Sync`, `Tip`, `TxChanged`,
    /// `BalanceChanged`, `PeersChanged` and `Warning` through the shared
    /// bus ([`crate::events::EventBus`]). A never-started `Core` yields a
    /// dead receiver (`recv()` → `Empty`) — the frozen signature has no
    /// error path.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event> {
        crate::core::with_runtime(|rt| Ok(rt.events.subscribe()))
            .unwrap_or_else(|_| crate::events::dead_receiver())
    }

    /// The cheap cached snapshot (balances, sync, tip, peers).
    ///
    /// Row 497 (P3-B4-3): a clone of the cache the runtime updates on
    /// every emitted event — no DB or peer I/O on the call. Before a
    /// start: the initial idle state.
    ///
    /// P3-B4-11 item 5: when a wallet is loaded, the balance fields are
    /// read from the ledger (the source of truth) instead of the event
    /// cache — a one-shot `rl-cli balance` emits no events, so the cache
    /// alone would print 0. No API change (same `Snapshot` shape).
    pub fn snapshot(&self) -> Snapshot {
        crate::core::with_runtime(|rt| {
            let mut snap = rt.events.snapshot();
            if rt.db.is_some()
                && let Ok(ledger) = crate::queries::open_ledger(rt)
                && let Ok(b) = ledger.balances()
            {
                snap.balances = crate::queries::map_balances(b);
            }
            Ok(snap)
        })
        .unwrap_or_else(|_| crate::events::initial_snapshot())
    }

    // wallet lifecycle

    /// Whether a wallet exists in this data dir and whether the vault is
    /// unlocked (P5-FX-001, Fable 001): the GUI's first-route decision — a
    /// wallet opens on the lock screen, a fresh dir on onboarding.
    ///
    /// Read from the runtime slot alone: no disk or network I/O beyond what
    /// [`Self::start`] already did. Before a `start` (or after a
    /// [`Self::shutdown`]): neither flag is set — the initial, empty state.
    pub fn wallet_status(&self) -> WalletStatus {
        crate::core::with_runtime(|rt| {
            Ok(WalletStatus {
                exists: rt.db.is_some(),
                unlocked: rt.is_unlocked(),
            })
        })
        .unwrap_or(WalletStatus {
            exists: false,
            unlocked: false,
        })
    }

    /// Create a wallet; returns the words exactly once (PLAN §4.7).
    pub async fn create_wallet(&self, _req: CreateWallet) -> Result<WalletInfo, CoreError> {
        crate::core::with_runtime(|rt| rt.create_wallet(&_req))
    }

    /// Restore from words|xpub|dumpwallet|wif (spec 13).
    pub async fn restore_wallet(&self, _req: RestoreWallet) -> Result<WalletInfo, CoreError> {
        crate::core::with_runtime(|rt| rt.restore_wallet(&_req))
    }

    /// Validate BIP39 words before a restore (onboarding word entry,
    /// PLAN §7.2): `Ok(())` when the words parse, count and checksum
    /// through rl-wallet's mnemonic parser. Pure parse — no runtime slot
    /// or wallet state is read, so it works before any wallet exists.
    /// A failure names the case (`WordError`), never the words.
    pub async fn check_words(&self, words: &str) -> Result<(), WordError> {
        crate::wallet_runtime::check_words(words)
    }

    /// Unlock the vault for keychain operations.
    ///
    /// P6-V17b (finding 066): the password alone. A wallet with two-step
    /// unlock on answers `SecondFactorRequired` and stays locked — use
    /// [`Self::unlock_with_code`]. P6-V17a: a successful unlock also opens
    /// the 5-minute spending window.
    pub async fn unlock(&self, _password: SecretString) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| rt.unlock(_password.as_bytes()))
    }

    /// Unlock with the password and, when two-step unlock (2FA) is on, a
    /// current authenticator code (P6-V17b, finding 066; the owner, 11-22).
    ///
    /// The password is judged first: a wrong one is `WrongPassword` and
    /// says nothing about the code. Then, with two-step unlock on: no code
    /// is `SecondFactorRequired` (no strike); a wrong one is
    /// `SecondFactorWrong` — or `ClockOff` when the block time points at
    /// this computer's clock — and counts; from the fifth wrong code in a
    /// row, and for a right code that was already used, the answer is
    /// `SecondFactorWait { seconds }`. A wallet without two-step unlock
    /// ignores `code`. The wrong-code counter is saved on disk, so a
    /// restart does not reset it.
    ///
    /// Two-step unlock is a rule this app enforces after the password has
    /// opened the vault. It protects this app on this computer; someone
    /// with a copy of the wallet file and the password can still open it.
    pub async fn unlock_with_code(
        &self,
        password: SecretString,
        code: Option<SecretString>,
    ) -> Result<LockStatus, CoreError> {
        crate::core::with_runtime(|rt| {
            rt.unlock_with_code(password.as_bytes(), code.as_ref().map(|c| c.as_str()))
        })
    }

    /// Lock the vault (drops in-memory key material).
    ///
    /// P6-V17a (finding 011): a lock also closes the spending window and
    /// drops every draft awaiting confirmation — a draft made before a lock
    /// is never confirmable after the next unlock.
    pub async fn lock(&self) {
        let _ = crate::core::with_runtime(|rt| {
            rt.lock();
            Ok(())
        });
    }

    /// Export the wallet's BIP39 words (P5-C1-2 decision 1, closed lane).
    ///
    /// Re-runs the KDF like [`Self::unlock`] to authenticate `password`:
    /// a wrong password is the typed `WrongPassword`, before any word is
    /// read. A wallet restored from an xpub or a WIF key holds no words —
    /// the typed `NoWords`. The words come back as a `Zeroizing` vec
    /// (no `Debug` of the material; the buffer wipes when the value
    /// drops), so a backup print or log can never carry them twice.
    /// The runtime's unlocked state is untouched (no keychain is
    /// (re-)materialized by this call).
    pub async fn export_words(
        &self,
        password: SecretString,
    ) -> Result<Zeroizing<Vec<String>>, CoreError> {
        // Zeroized from the first copy (decision 4 discipline).
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.export_words(&pw))
    }

    /// [`Self::export_words`] for a wallet with two-step unlock on
    /// (P6-V17b, finding 066): the password and a current code, every
    /// time — also while the wallet is unlocked and inside an open
    /// spending window. Without two-step unlock `code` is ignored.
    /// [`Self::export_words`] itself answers `SecondFactorRequired` on
    /// such a wallet.
    pub async fn export_words_with_code(
        &self,
        password: SecretString,
        code: Option<SecretString>,
    ) -> Result<Zeroizing<Vec<String>>, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| {
            rt.export_words_with_code(&pw, code.as_ref().map(|c| c.as_str()))
        })
    }

    /// Change the wallet password (P5-C1-2 decision 2, closed lane):
    /// verify `old`, then re-encrypt the vault blob under `new` with a
    /// fresh nonce in ONE database transaction (PLAN §6.2) — a wrong old
    /// password rolls the transaction back and the row stays put. The
    /// in-memory key material is unaffected (the same secrets are
    /// re-encrypted, not replaced); the next `unlock` needs `new`.
    pub async fn change_password(
        &self,
        old: SecretString,
        new: SecretString,
    ) -> Result<(), CoreError> {
        let o = Zeroizing::new(old.as_bytes().to_vec());
        let n = Zeroizing::new(new.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.change_password(&o, &n))
    }

    /// [`Self::change_password`] for a wallet with two-step unlock on
    /// (P6-V17b, finding 066): the old password, then a current code,
    /// checked between the old-password check and the commit — a wrong old
    /// password says nothing about the code, and a refused code changes
    /// nothing. Two-step unlock survives the change. Without two-step
    /// unlock `code` is ignored; [`Self::change_password`] itself answers
    /// `SecondFactorRequired` on such a wallet.
    pub async fn change_password_with_code(
        &self,
        old: SecretString,
        new: SecretString,
        code: Option<SecretString>,
    ) -> Result<(), CoreError> {
        let o = Zeroizing::new(old.as_bytes().to_vec());
        let n = Zeroizing::new(new.as_bytes().to_vec());
        crate::core::with_runtime(|rt| {
            rt.change_password_with_code(&o, &n, code.as_ref().map(|c| c.as_str()))
        })
    }

    /// Start turning two-step unlock (2FA) on (P6-V17b, finding 066): make
    /// the authenticator secret and hand back what the setup page shows
    /// once — the setup key, the QR content and, for a wallet without
    /// recovery words, the one reset code. Nothing is written: the secret
    /// is held in memory for five minutes, until
    /// [`Self::confirm_second_factor_setup`], a lock or
    /// [`Self::cancel_second_factor_setup`]. The wallet must be unlocked
    /// and two-step unlock off. No password here: it is asked once, at the
    /// confirm, which is the call that writes.
    pub async fn begin_second_factor_setup(&self) -> Result<SecondFactorSetup, CoreError> {
        crate::core::with_runtime(|rt| rt.begin_second_factor_setup())
    }

    /// Drop a setup that was started and not confirmed (the page was left).
    pub async fn cancel_second_factor_setup(&self) {
        let _ = crate::core::with_runtime(|rt| {
            rt.pending_setup = None;
            Ok(())
        });
    }

    /// Finish the setup: only a correct `code` from the new secret turns
    /// two-step unlock on, and only the `password` writes it into the
    /// vault (P6-V17b). A wrong code is `SecondFactorWrong` and no strike;
    /// a wrong password is `WrongPassword`; either leaves the setup open
    /// for another try. From then on every unlock asks for a code.
    pub async fn confirm_second_factor_setup(
        &self,
        password: SecretString,
        code: SecretString,
    ) -> Result<LockStatus, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.confirm_second_factor_setup(&pw, code.as_str()))
    }

    /// Turn two-step unlock off: the password and a current code
    /// (P6-V17b). To move to a new phone, turn it off and set it up again.
    pub async fn disable_second_factor(
        &self,
        password: SecretString,
        code: SecretString,
    ) -> Result<LockStatus, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.disable_second_factor(&pw, code.as_str()))
    }

    /// Lost the authenticator, a wallet with recovery words (P6-V17b;
    /// The owner, 11-22): the password and the words (plus the BIP39
    /// passphrase if the wallet has one) turn two-step unlock off. The
    /// words must give this wallet's own seed; they add no weakness, since
    /// they already control the wallet. The wallet stays as it is — labels,
    /// history, settings — and locked: unlock with the password next.
    ///
    /// Any failure (wrong password, wrong words, a wallet without words)
    /// is the same `SecondFactorWrong` and one strike, counted and delayed
    /// like a wrong code; nothing says which input was wrong. The reset is
    /// recorded ([`LockStatus::second_factor_reset`]) until two-step
    /// unlock is on again.
    pub async fn reset_second_factor_with_words(
        &self,
        password: SecretString,
        words: SecretString,
        passphrase: Option<SecretString>,
    ) -> Result<(), CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        let passphrase = passphrase.unwrap_or_default();
        crate::core::with_runtime(|rt| {
            rt.reset_second_factor_with_words(&pw, words.as_str(), passphrase.as_str())
        })
    }

    /// A forgotten password (P6-X140): the recovery words, and the
    /// passphrase when the wallet has one, set a new password. The wallet
    /// must be locked and stays locked; two-step unlock goes off. Refused
    /// with nothing changed when the words are not this wallet's, when the
    /// wallet holds imported keys (the words cannot bring those back), or
    /// when the new password breaks the rule. See [`crate::password_reset`].
    pub async fn reset_password_with_words(
        &self,
        words: SecretString,
        passphrase: Option<SecretString>,
        new_password: SecretString,
    ) -> Result<(), crate::password_reset::PasswordResetError> {
        let passphrase = passphrase.unwrap_or_default();
        crate::core::with_runtime(|rt| {
            Ok(rt.reset_password_with_words(
                words.as_str(),
                passphrase.as_str(),
                new_password.as_str(),
            ))
        })?
    }

    /// Lost the authenticator, a wallet made only from imported keys
    /// (P6-V17b; the owner, 11-22): the password and the one reset code shown
    /// at setup turn two-step unlock off. Only the code's hash is stored,
    /// inside the vault; each new setup makes a new code. Same rules as
    /// [`Self::reset_second_factor_with_words`].
    pub async fn reset_second_factor_with_code(
        &self,
        password: SecretString,
        reset_code: SecretString,
    ) -> Result<(), CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.reset_second_factor_with_code(&pw, reset_code.as_str()))
    }

    // queries

    /// Transaction history rows matching the filter.
    ///
    /// Row 526 (P3-B4-1): rows over B1's ledger (no SPV yet) — the
    /// [`HistoryQuery`] filters apply to the stored `time`, labels, assets
    /// and row cap. The frozen signature carries no error channel: no
    /// wallet means an empty history, any other failure (corrupt ledger
    /// data) fails loudly with the typed message — never secret material,
    /// as in [`Self::receive_address`].
    pub async fn history(&self, q: HistoryQuery) -> Vec<TxSummary> {
        match crate::core::with_runtime(|rt| crate::queries::history(rt, &q)) {
            Ok(rows) => rows,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("history failed (ledger data): {e}"),
        }
    }

    /// P6-X23 (contract addition): every wallet transaction with a time in
    /// `from..=to` (Unix seconds, inclusive; `None` = open), newest first,
    /// whatever it moved — [`Self::history`]'s base RTM view and every
    /// asset's view in one read. The CSV export reads this: an asset
    /// transaction that moved no RTM is in no base row, and the wallet may
    /// no longer hold that asset. No wallet reads as empty; corrupt ledger
    /// data is a typed error.
    ///
    /// # Errors
    /// The ledger's typed error (never secret material).
    pub async fn history_all(
        &self,
        from: Option<i64>,
        to: Option<i64>,
    ) -> Result<Vec<TxSummary>, CoreError> {
        match crate::core::with_runtime(|rt| crate::queries::history_every_view(rt, from, to)) {
            Err(CoreError::NoWallet) => Ok(Vec::new()),
            other => other,
        }
    }

    /// P6-X144 (contract addition): the wallet's `limit` newest transactions
    /// of kind `TxKind::Asset`, newest first — whether they moved RTM or not,
    /// each with its full detail. The Assets page's "Recent activity" section
    /// reads this. No wallet reads as empty; corrupt ledger data is a typed
    /// error.
    ///
    /// # Errors
    /// The ledger's typed error (never secret material).
    pub async fn recent_assets(&self, limit: u32) -> Result<Vec<TxDetail>, CoreError> {
        match crate::core::with_runtime(|rt| crate::queries::recent_assets(rt, limit)) {
            Err(CoreError::NoWallet) => Ok(Vec::new()),
            other => other,
        }
    }

    /// P6-X142: which kinds of transaction this wallet has ever had (a wallet
    /// without futures and assets shows no switches for them in Activity).
    /// No wallet reads as none; corrupt ledger data is a typed error.
    ///
    /// # Errors
    /// The ledger's typed error (never secret material).
    pub async fn history_kinds(&self) -> Result<TxKinds, CoreError> {
        match crate::core::with_runtime(|rt| crate::queries::history_kinds(rt)) {
            Err(CoreError::NoWallet) => Ok(TxKinds {
                rtm: false,
                futures: false,
                assets: false,
            }),
            other => other,
        }
    }

    /// Full detail for one tx (`None` if unknown).
    ///
    /// Row 531 (P3-B4-1): fee math from known inputs — `miner_fee_sats` is
    /// `sum(inputs) − sum(outputs)` when every input value is ledger-known.
    /// No wallet reads as "unknown" (`Ok(None)`).
    ///
    /// # Errors
    /// The ledger's typed error (a stored row that no longer reads, such as
    /// an undecodable tx body): P6-X24 (X23 review, AGENTS rule 5) made it
    /// an error, not a panic.
    pub async fn tx_detail(&self, txid: Txid) -> Result<Option<TxDetail>, CoreError> {
        match crate::core::with_runtime(|rt| crate::queries::tx_detail(rt, txid)) {
            Err(CoreError::NoWallet) => Ok(None),
            other => other,
        }
    }

    /// Asset balances (spec 06).
    ///
    /// Row 536 (P4-B2-1): one [`AssetBalance`] per held asset — the
    /// ledger's unspent, live asset coins aggregated. `balance` sums base
    /// units; for unique assets each coin contributes the range
    /// `[unique_id, unique_id + amount/COIN)` and adjacent or overlapping
    /// ranges merge (`unique_ids` is the merged ranges as flat
    /// `[start, end, …]` pairs, end exclusive). `meta` is filled from the
    /// resolver's cache (P4-A3); `None` for an asset with no resolved
    /// row.
    pub async fn assets(&self) -> Vec<AssetBalance> {
        match crate::core::with_runtime(|rt| crate::queries::assets(rt)) {
            Ok(list) => list,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("assets failed (ledger data): {e}"),
        }
    }

    /// The cached source of one asset's metadata (P4-A3, PLAN §6.8):
    /// which ladder rung — the proven NewAsset payload (`Verified`), an
    /// explorer reply (`Unverified`) or nothing (`Raw`) — produced the
    /// row for the id; `None` when the wallet has no resolved row for it.
    ///
    /// `draft_asset_send` (P4-B3-2) consumes this: an asset send is
    /// refused unless the source is `Verified` — sending an asset stays
    /// disabled until its decimals come from a verified source
    /// (PLAN §6.8).
    pub async fn asset_meta_source(&self, asset_id: &str) -> Option<crate::asset_meta::MetaSource> {
        match crate::core::with_runtime(|rt| crate::queries::asset_meta_source(rt, asset_id)) {
            Ok(v) => v,
            Err(CoreError::NoWallet) => None,
            Err(e) => panic!("asset_meta_source failed (ledger data): {e}"),
        }
    }

    /// One user-requested asset resolve (P5-FX-024b, Fable 024 item 2,
    /// PLAN §6.8's "one-time sheet").
    ///
    /// A `Verified` cached row answers without touching the network.
    /// Otherwise it asks the configured Electrum servers for a proof —
    /// EVEN WHEN THE ELECTRUM FAST PATH IS OFF (the default): the user's
    /// explicit request for this resolve is the consent for the contact;
    /// nothing calls this automatically. With no server configured it
    /// fails with [`CoreError::NoElectrumServers`] (the GUI's verify
    /// sheet names that state and disables its Verify button).
    ///
    /// The resolve is synchronous: the ladder drives its own single-thread
    /// runtime. Never call it from inside one (the GUI door runs it on
    /// the Core command thread).
    pub fn resolve_asset(
        &self,
        asset_id: &str,
    ) -> Result<crate::asset_meta::CachedMeta, CoreError> {
        crate::spv::spv_resolve_asset(asset_id)
    }

    /// Future locks with countdown state (§6.7).
    ///
    /// Row 541 (P3-B4-1): lists the ledger's unspent
    /// `FLAG_FUTURE_LOCKED` coins — triggers decode from each coin's
    /// creating future tx, `spendable` mirrors the ledger's
    /// `validateFutureCoin` rule (either trigger fires, §3.5).
    ///
    /// P6-FUT-1 (contract change): also lists the futures this wallet
    /// SENT for other people — a tracked future tx whose lock output pays
    /// an address we do not own (one [`FutureDirection::Outgoing`] row
    /// per such tx, `recipient` the payee, `spendable` always `false`).
    /// A future sent to ourselves stays one `Incoming` row (our coin).
    pub async fn futures(&self) -> Vec<FutureLock> {
        match crate::core::with_runtime(|rt| crate::queries::futures(rt)) {
            Ok(list) => list,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("futures failed (ledger data): {e}"),
        }
    }

    /// A fresh receive address for the default account.
    pub async fn receive_address(&self, _label: Option<String>) -> Address {
        // Precondition (v0): a started runtime with an open wallet — the
        // frozen signature has no error channel, so a violated precondition
        // fails loudly with the typed message (never secret material).
        match crate::core::with_runtime(|rt| rt.receive_address(_label.as_deref())) {
            Ok(addr) => addr,
            Err(e) => panic!("receive_address precondition violated: {e}"),
        }
    }

    /// The lowest ALLOCATED external address that has never been paid
    /// (P5-FX-019a, the owner's D7): the address the Receive screen shows on
    /// entry. It allocates only when there is none, so a plain read neither
    /// burns an address nor advances the persisted counter. Typed errors for
    /// a not-started runtime or a missing wallet (no loud-fail, unlike the
    /// v0 [`Self::receive_address`]).
    pub async fn current_receive_address(&self) -> Result<Address, CoreError> {
        crate::core::with_runtime(|rt| rt.current_receive_address())
    }

    /// Allocate a FRESH receive address (P5-FX-019a, the owner's D7): the
    /// "New address" action. Like [`Self::receive_address`] it derives,
    /// persists and advances the counter — but it refuses with
    /// [`CoreError::TooManyUnused`] when 20 consecutive external addresses
    /// are already unused, so the run of handed-out addresses stays inside
    /// the words-restore gap (50).
    pub async fn new_receive_address(&self) -> Result<Address, CoreError> {
        crate::core::with_runtime(|rt| rt.new_receive_address())
    }

    /// Where this wallet's new addresses come from (P6-X74, contract
    /// change: additive, read-only): its own key chain, imported keys, its
    /// words, and whether the imported-key warning was acknowledged. A
    /// local DB read; no key is used. No wallet is the typed `NoWallet`.
    pub async fn address_source(&self) -> Result<AddressSource, CoreError> {
        crate::core::with_runtime(|rt| rt.address_source())
    }

    /// Record in the wallet's own file that the user acknowledged the
    /// imported-key warning (P6-X74, contract change: additive), so it is
    /// shown once per wallet. Writes one settings row; touches no key,
    /// address or counter. No wallet is the typed `NoWallet`.
    pub async fn acknowledge_imported_key_warning(&self) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| rt.acknowledge_imported_key_warning())
    }

    /// Set or delete the address book label for `address` (PLAN §7.2
    /// Receive screen): `Some(label)` upserts the row, `None` deletes it.
    /// History labels resolve through this book — a tx row shows the
    /// label of its first labelled output (P3-B4-1). Typed errors for a
    /// not-started runtime or missing wallet.
    ///
    /// P6-BOOK-1 (contract change): the book splits into contacts and
    /// own-address labels by the `kind` column. Overwriting an existing
    /// CONTACT name needs the explicit `replace` flag (the GUI asks first);
    /// without it Core returns the typed
    /// [`CoreError::LabelAlreadySaved`] naming the saved name. Labels on
    /// the wallet's OWN addresses (receive, dump import, tx-detail edits)
    /// upsert without the flag. Name validation is unchanged (P5-FX-025).
    pub async fn set_label(
        &self,
        address: Address,
        label: Option<String>,
        replace: bool,
    ) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| rt.set_label(&address, label.as_deref(), replace))
    }

    /// The address book's CONTACT half (P6-BOOK-1, contract change):
    /// labels on addresses that are not the wallet's own (address →
    /// label), ordered by address. No wallet reads as an empty book, as
    /// in [`Self::history`]; corrupt book data fails loudly. Own-address
    /// labels — the other half — come from [`Self::own_labels`]; history
    /// keeps resolving through both.
    pub async fn address_book(&self) -> Vec<(Address, String)> {
        match crate::core::with_runtime(|rt| rt.address_book()) {
            Ok(rows) => rows,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("address_book failed (wallet data): {e}"),
        }
    }

    /// The address book's OWN half (P6-BOOK-1, contract change): labels
    /// on the wallet's own addresses (dump-import, `receive_address`,
    /// tx-detail edits — kind `own`), address → label, ordered by
    /// address. Same no-wallet and corrupt-data behaviour as
    /// [`Self::address_book`].
    pub async fn own_labels(&self) -> Vec<(Address, String)> {
        match crate::core::with_runtime(|rt| rt.own_labels()) {
            Ok(rows) => rows,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("own_labels failed (wallet data): {e}"),
        }
    }

    /// The wallet's receiving addresses (P6-V11, Fable 015 — an additive
    /// call): the EXTERNAL chain only (change addresses are never listed),
    /// newest index first, `limit` rows from `offset` (the screen pages 100
    /// at a time). Each row carries its own-address label and what it has
    /// received; `used` means "ever received" (a spent coin keeps its
    /// `utxos` row, so this agrees with the 20-unused brake). Works on a
    /// locked or watch-only wallet (it reads the wallet file only).
    pub async fn receive_addresses(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ReceiveAddress>, CoreError> {
        crate::core::with_runtime(|rt| rt.receive_addresses(offset, limit))
    }

    // spending: build → review → confirm

    /// Build an RTM spend (optionally wrapped in a future).
    ///
    /// Row 553 (P3-B3-2; P4-B1-2): B2's selection + B3-1's builder; the fee
    /// rate is the request's, else the wallet setting, else the MINIMUM
    /// preset (1 sat/vB; P6-V06). A future wrapper (P4-B1-2) is built through `build_future`:
    /// the special fee comes from spork 22 in the SPV chain store (`Draft.
    /// special_fee_sats = fee × COIN`, with a warning naming it); refused
    /// with a typed error when spork 22 is unknown (no sync yet), when both
    /// triggers are absent, or when `updatable_by_destination` is set (the
    /// v0 builder hardcodes it `false`, spec 05 §3.5).
    ///
    /// `FirstScanPending` (P6-X77-f1) while the wallet's saved
    /// first-scan-pending flag is set: restore and key import write it,
    /// and until a round ends with the scan settled — across restarts,
    /// a paused first scan, and every app start of an already-settled
    /// wallet (X77 review C1-C2; the live sync line could not see those) —
    /// Send and Send all refuse. No key (created or older wallets) =
    /// allowed; an unreadable ledger = refused (fail closed).
    pub async fn draft_send(&self, req: SendRequest) -> Result<Draft, CoreError> {
        crate::core::with_runtime(|rt| crate::send::draft_send(rt, &req))
    }

    /// Build an asset spend (spec 06 §3.6).
    ///
    /// Row 558 (P4-B3-2): refused unless the asset's decimals come from a
    /// verified source (P4-A3, PLAN §6.8) — a missing row, an `Unverified`
    /// (explorer) row or a `Raw` row refuses before any state is touched.
    /// Then it builds through P4-B3-1 (asset selection + an RTM fee coin;
    /// asset outputs carry 0 RTM) and returns a [`Draft`] that
    /// [`Core::confirm`] signs through the builder's `build_asset`.
    pub async fn draft_asset_send(&self, req: AssetSendRequest) -> Result<Draft, CoreError> {
        crate::core::with_runtime(|rt| crate::send::draft_asset_send(rt, &req))
    }

    /// Build an asset create for review (P6-AS4; asset-create spec 3.2,
    /// card A4). Refuses, before any coin is picked, with the spec's
    /// sentence (`CoreError::Other`): a form value outside spec 1.4, a
    /// watch-only wallet (S-R6), no spork-22 row (S-R1), asset creation off
    /// (S-R2), a fee above 255 RTM (S-R3), an owner the wallet cannot sign
    /// for; then too few RTM coins (S-R5). RTM coins only, one change
    /// output always. [`Core::confirm`] re-reads the fee (S-R4 when it
    /// changed), builds and self-checks the type-8 tx, and sends it to one
    /// peer first; a refusal comes back as `BroadcastRejected` with the
    /// spec's S-E1/S-E2/S-E6 text, never retried.
    pub async fn draft_asset_create(
        &self,
        req: AssetCreateRequest,
    ) -> Result<AssetCreateDraft, CoreError> {
        crate::core::with_runtime(|rt| crate::asset_issue::draft_asset_create(rt, &req))
    }

    /// The owner picker for [`Self::draft_asset_create`] (P6-AS4): the
    /// addresses whose keys this wallet holds — `Your first address`
    /// (receive index 0) first, then the other receive addresses by index,
    /// then imported keys' addresses — with their own labels. A watch-only
    /// wallet refuses (S-R6); a locked one is `WalletLocked`.
    pub async fn asset_owner_choices(&self) -> Result<Vec<AssetOwnerChoice>, CoreError> {
        crate::core::with_runtime(crate::asset_issue::asset_owner_choices)
    }

    /// The assets this wallet owns (P6-AS5; asset-create spec 3.4): plain
    /// root assets created by a type-8 tx in the wallet's ledger (our own
    /// broadcast, or any in a block) whose owner key the wallet can sign
    /// with, with their confirmed and pending mints. A create whose owner
    /// key is not ours is never listed (fail closed); a watch-only wallet
    /// owns none; a locked one is `WalletLocked`. Reading also writes the
    /// verified `asset_meta` row of a confirmed create once, from the raw
    /// tx itself, so the asset send gate opens without a lookup.
    pub async fn owned_assets(&self) -> Result<Vec<OwnedAsset>, CoreError> {
        crate::core::with_runtime(|rt| crate::asset_issue::owned_assets(rt))
    }

    /// Build a mint of an owned asset for review (P6-AS5; asset-create spec
    /// 3.3). Refuses, before any coin is picked, with a sentence
    /// (`CoreError::Other`): a watch-only wallet (S-R6), an asset this
    /// wallet does not own, a creating tx not in a block yet, a mint of
    /// ours still waiting for a block, every mint used, a wallet not synced
    /// to the tip (spec R2: a stale supply count is a bad signature), then
    /// the fee gate (S-R1/S-R2/S-R3) and too few RTM coins (S-R5). The
    /// asset's fields and target come from the wallet's own copy of the
    /// creating tx, whose hash is the asset id; RTM coins only, one change
    /// output always. [`Core::confirm`] re-reads the fee (S-R4) and the
    /// mint count, signs with the owner key and self-checks the type-10 tx
    /// before it goes out; a refusal comes back as `BroadcastRejected` with
    /// the spec's S-E2..S-E6 text, never retried.
    pub async fn draft_asset_mint(&self, asset_id: &str) -> Result<AssetMintDraft, CoreError> {
        crate::core::with_runtime(|rt| crate::asset_issue::draft_asset_mint(rt, asset_id))
    }

    /// Test support (P6-AS5): publish a sync state on the event stream, as
    /// the live sync does. A mint is refused until the wallet is synced
    /// (spec R2), and an offline test has no sync to get there. Only the
    /// cached progress changes (the next real sync event replaces it); no
    /// production caller.
    #[doc(hidden)]
    pub async fn test_publish_sync(&self, phase: SyncPhase, height: u32) {
        let _ = crate::core::with_runtime(|rt| {
            rt.events.emit(Event::Sync(SyncProgress {
                phase,
                height,
                target_height: height,
                peers: 0,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }));
            Ok(())
        });
    }

    /// Test support (P6-AS6, A5 review C2): set the scan's state slot
    /// ([`crate::spv::spv_scan_state`]) as the live sync does when its scan
    /// settles at the tip or falls behind. A mint is refused until the scan
    /// has settled, and an offline test has no scan to get there. The next
    /// real scan step replaces it; no production caller.
    #[doc(hidden)]
    pub fn test_set_scan_state(&self, state: crate::spv::ScanState) {
        crate::spv::set_scan_state(state);
    }

    /// Sign, finalize and broadcast the draft.
    ///
    /// Row 567 (P3-B3-2): unlock check (wrong password → `WrongPassword`
    /// before the draft is consumed), B3-1 build + `verify_signed`, then
    /// the wired [`crate::broadcast::Broadcaster`]. The runtime guard is
    /// dropped before the `.await` (never held across it).
    ///
    /// P3-G-F2: the broadcaster is fetched BEFORE `prepare_confirm`, so a
    /// send that cannot go out (no broadcaster wired) signs and saves
    /// nothing — the draft survives and no change-address row lands in the
    /// ledger. On mainnet the CLI now wires the embedded seeds by default,
    /// so this error names `--connect` (the regtest path without it).
    ///
    /// Fable F13: ONE derivation per send — the unlock authenticates the
    /// password once (a wrong password is `WrongPassword` even when the
    /// vault is already unlocked; `load_vault` re-runs the KDF either way)
    /// and `prepare_confirm` reuses the loaded keychain instead of
    /// re-unlocking. Expired drafts (older than the 10-minute TTL) are
    /// purged before the lookup, so an expired id keeps its `UnknownDraft`
    /// error and releases its reserved change index. The vault's at-rest
    /// lock is untouched (nothing persists the key); the runtime is left
    /// unlocked, as before.
    ///
    /// P6-V17a (finding 011, the owner, 11-22): the password is still checked
    /// first, then the one confirm rule applies (see
    /// [`Self::confirm_unlocked`]). For a wallet without two-step unlock
    /// nothing changes for the caller: the right password re-opens the
    /// vault as before and, being the proof that opens the spending window,
    /// opens it. With two-step unlock on, the password alone neither
    /// unlocks a locked wallet (`SecondFactorRequired`) nor opens a window:
    /// the send goes out only if the wallet is unlocked and its window is
    /// open (or "Ask again before sending" is off).
    pub async fn confirm(&self, draft: DraftId, password: SecretString) -> Result<Txid, CoreError> {
        // P5-C1-2 decision 4: the password bytes are held in `Zeroizing`
        // from the first copy — the old `to_string().into_bytes()` left a
        // plain `Vec<u8>` alive until the send finished without wiping it.
        // The buffer is zeroed when `pw` drops (end of this call), even
        // after a broadcast failure.
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        let (tx, b) = crate::core::with_runtime(|rt| {
            // The password first: a wrong one fails with the frozen
            // `WrongPassword` before any other check. Fable F13: one KDF
            // run per send — the confirm rule signs without another.
            rt.authorize_legacy_confirm(&pw)?;
            rt.confirm_gate(draft)
        })?;
        let sent = b.broadcast(&tx).await;
        // P6-V33 (addition G): `prepare_confirm` held the draft's inputs and
        // change index across the broadcast; release them now it returned.
        // A runtime that is gone has nothing left to release. P6-V06: a
        // refusal for the fee is remembered first (the entry still names
        // the inputs) for one `redraft_at_priority`. P6-AS4: an asset
        // create's refusal becomes the spec's sentence, and its new owner
        // address is labelled once it is out.
        let spoken = crate::core::with_runtime(|rt| {
            crate::send::note_refusal(rt, draft, &sent);
            let spoken = crate::asset_issue::after_broadcast(rt, draft, &sent);
            crate::send::release_confirmed(rt, draft);
            Ok(spoken)
        })
        .ok()
        .flatten();
        sent.map_err(|e| spoken.unwrap_or(e))
    }

    /// Sign, finalize and broadcast the draft of an unlocked wallet, with
    /// no password (P6-V17a, finding 011). The one confirm rule, enforced
    /// here in Core for the GUI and the CLI alike:
    ///
    /// 1. the wallet is unlocked, else `WalletLocked`;
    /// 2. the draft is known and not expired, else `UnknownDraft`;
    /// 3. "Ask again before sending" is off, or the 5-minute spending
    ///    window is open — else `SpendingWindowClosed`, and the draft is
    ///    **kept**: open the window ([`Self::open_spending_window`]) and
    ///    call again;
    /// 4. a broadcaster is wired; then the draft is signed and sent.
    ///
    /// The window is checked once, before signing: a send that started
    /// inside it finishes. Sends never extend the window.
    pub async fn confirm_unlocked(&self, draft: DraftId) -> Result<Txid, CoreError> {
        let (tx, b) = crate::core::with_runtime(|rt| rt.confirm_gate(draft))?;
        let sent = b.broadcast(&tx).await;
        // P6-V33 (addition G), as in `confirm`: release the hold
        // `prepare_confirm` left across the broadcast (P6-V24a: the V17/V33
        // merge missed this path). P6-V06: remember a fee refusal first.
        // P6-AS4: an asset create's outcome, as in `confirm`.
        let spoken = crate::core::with_runtime(|rt| {
            crate::send::note_refusal(rt, draft, &sent);
            let spoken = crate::asset_issue::after_broadcast(rt, draft, &sent);
            crate::send::release_confirmed(rt, draft);
            Ok(spoken)
        })
        .ok()
        .flatten();
        sent.map_err(|e| spoken.unwrap_or(e))
    }

    /// "Send again at Priority (2 sat/vB)" (P6-V06, finding 004, the owner
    /// 11-22; additive contract change): after [`Self::confirm`] or
    /// [`Self::confirm_unlocked`] of `refused` failed with
    /// `BroadcastRejected` for its fee (its `fee` flag, P6-X83), build a NEW draft for
    /// review that spends EXACTLY the refused transaction's inputs, in the
    /// same order, to the same recipient for the same amount at the
    /// Priority preset — only the fee and the change move, so at most one
    /// of the two can ever confirm. Nothing is signed or sent: the draft is
    /// confirmed like any other, after the user's review.
    ///
    /// Single use (the remembered refusal is taken). Refused when there is
    /// no such refusal (`UnknownDraft` — also for a Max, fee-included,
    /// future or asset send, which keep no request to repeat), when the
    /// refused send already paid Priority or more, or when any input is no
    /// longer available (spent, held by a send in flight or an input
    /// consolidation). No hold is released for it.
    pub async fn redraft_at_priority(&self, refused: DraftId) -> Result<Draft, CoreError> {
        crate::core::with_runtime(|rt| crate::send::redraft_at_priority(rt, refused))
    }

    /// The lock state for the lock screen, the review sheet and the lock
    /// icon (P6-V17a): exists / unlocked, whether two-step unlock is on,
    /// "Ask again before sending", and the seconds left in the spending
    /// window. A slot read plus one small local row read — no network, no
    /// KDF; before a `start` it is the no-wallet state. Callers keep their
    /// own countdown from `spend_secs_left` and ask again when it reaches
    /// zero; the idle auto-lock countdown is the GUI's own (Core sees no
    /// input). It takes the runtime slot like every call, so a GUI asks
    /// through its Core handle, not on the UI thread (an unlock in flight
    /// holds the slot for its KDF run).
    pub fn lock_status(&self) -> LockStatus {
        crate::core::with_runtime(|rt| Ok(rt.lock_status())).unwrap_or_default()
    }

    /// Open the 5-minute spending window (P6-V17a, finding 011; the owner
    /// 11-22), or restart it at 5:00. Two-step unlock on: a current
    /// authenticator code opens it, no password. Off: the password does.
    /// The wallet must be unlocked (`WalletLocked`). With "Ask again before
    /// sending" off there is no window: `Ok`, nothing checked.
    ///
    /// Errors: `WrongPassword`; with two-step unlock on, a password proof
    /// is `SecondFactorRequired` and a code is judged like any other
    /// (`SecondFactorWrong`, `SecondFactorWait`, `ClockOff`).
    pub async fn open_spending_window(&self, proof: SpendProof) -> Result<LockStatus, CoreError> {
        crate::core::with_runtime(|rt| rt.open_spending_window(&proof))
    }

    /// Turn "Ask again before sending" on or off (P6-V17a, finding 011;
    /// on by default). Off = no spending window: an unlocked wallet sends
    /// without a further check until it locks — anyone at this computer
    /// can send while the wallet is unlocked.
    ///
    /// The switch is stored inside the encrypted vault, so editing the
    /// wallet file cannot flip it and **either direction needs the
    /// password** (`WrongPassword` changes nothing). Turning it **off**
    /// also needs a `code` when two-step unlock is on. The wallet must be
    /// unlocked. Afterwards the window is closed: turning the switch back
    /// on hands out no window.
    pub async fn set_ask_again(
        &self,
        on: bool,
        password: SecretString,
        code: Option<SecretString>,
    ) -> Result<LockStatus, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.set_ask_again(on, &pw, code.as_ref().map(|c| c.as_str())))
    }

    /// Build a sweep draft: move EVERY imported coin into a fresh address
    /// of the HD account (Fable F11, PLAN §6.1).
    ///
    /// Offered, never automatic: this returns a [`Draft`] — the caller
    /// shows it and confirms with [`Core::confirm`] (the CLI needs `--yes`).
    /// `to_internal` targets the internal (change) chain; otherwise a
    /// fresh external (receive) address. The miner fee is the wallet
    /// setting's rate (else the MINIMUM preset) at the exact one-payment
    /// size; a sub-dust result or insufficient funds refuse before any
    /// state is touched.
    ///
    /// A WIF-only wallet (no keychain) is refused with a message
    /// explaining why — there is no HD account to sweep into.
    pub async fn sweep(&self, to_internal: bool) -> Result<Draft, CoreError> {
        crate::core::with_runtime(|rt| crate::send::sweep_imported(rt, to_internal))
    }

    // dust (P6-X81): the Dust list — frozen dust, Unfreeze (P6-X81b:
    // "Sweep alone" is gone — a coin of at most 148 sats can never pay
    // the 192 sat a one-coin sweep costs)

    /// The wallet's frozen coins (P6-X81), in ledger order. Incoming dust
    /// payments are booked frozen automatically; this lists them for the
    /// Dust screen (Unfreeze). A frozen pending coin is
    /// listed too — the user must be able to unfreeze it without waiting
    /// for confirmation.
    ///
    /// Errors: `NoWallet`; `Other` wrapping the ledger's typed error.
    pub async fn list_dust(&self) -> Result<Vec<DustCoin>, CoreError> {
        crate::core::with_runtime(|rt| {
            let db = crate::send::wallet_db(rt)?;
            let ledger = Ledger::open_read_only(db.path(), rt.params)
                .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
            let rows = ledger
                .frozen_coins()
                .map_err(|e: LedgerError| CoreError::Other(format!("frozen coins: {e}")))?;
            Ok(rows
                .into_iter()
                .map(|v| DustCoin {
                    txid: v.txid,
                    vout: v.vout,
                    address: v.address,
                    amount_sat: v.amount_sat,
                    status: match v.status {
                        rl_wallet::ledger::TxStatus::Unverified => TxStatus::Unverified,
                        rl_wallet::ledger::TxStatus::Pending => TxStatus::Unconfirmed,
                        rl_wallet::ledger::TxStatus::Instant => TxStatus::Instant,
                        rl_wallet::ledger::TxStatus::Confirmed => TxStatus::Confirmed,
                        rl_wallet::ledger::TxStatus::Final => TxStatus::Final,
                        rl_wallet::ledger::TxStatus::Conflicted => TxStatus::Conflicted,
                        rl_wallet::ledger::TxStatus::Dropped => TxStatus::Dropped,
                    },
                })
                .collect())
        })
    }

    /// Unfreeze one coin (P6-X81, from the Dust list): it becomes
    /// selectable again — Send and consolidation may take it.
    ///
    /// Errors: `NoWallet`; `Other("unknown coin: <txid>:<vout>")` when the
    /// outpoint is not a coin this wallet holds (the ledger's typed error,
    /// no secret material).
    pub async fn unfreeze_coin(&self, txid: Txid, vout: u32) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| {
            let db = crate::send::wallet_db(rt)?;
            let ledger = Ledger::open(db.path(), rt.params)
                .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
            ledger
                .unfreeze_coin(&txid, vout)
                .map_err(|e: LedgerError| CoreError::Other(e.to_string()))
        })
    }

    // smartnode collateral lock (P6-X88, spec SMARTNODE-CORE-SPEC F5)

    /// The wallet's smartnode collateral coins, each with its lock state
    /// (P6-X88, contract change). A coin of exactly the payable collateral
    /// (1,800,000 RTM on mainnet) that is mined, not a coinbase and not an
    /// asset is LOCKED by default: no draft path selects it (Send, Send
    /// max, asset sends, futures, sweeps, input consolidation) until it is
    /// unlocked with [`Self::set_collateral_locked`]. Reads the ledger
    /// only; no key is needed. Errors: `NoWallet`, ledger read errors.
    pub async fn collateral_coins(&self) -> Result<Vec<CollateralCoin>, CoreError> {
        crate::core::with_runtime(|rt| crate::collateral::collateral_coins(rt))
    }

    /// Lock (`true`) or unlock (`false`) ONE collateral coin, persisted in
    /// the wallet (P6-X88, contract change). There is no global off.
    /// Errors: `NoWallet`; `Other("That coin is no longer a smartnode
    /// collateral in this wallet.")` for a coin that is not one of
    /// [`Self::collateral_coins`] now; `Other("This coin is in a
    /// consolidation that is being sent. Lock it once that finishes.")` when
    /// locking a coin a consolidation holds (P6-X88c; unlocking is never
    /// refused); the store's write error.
    pub async fn set_collateral_locked(
        &self,
        outpoint: OutPoint,
        locked: bool,
    ) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| crate::collateral::set_locked(rt, outpoint, locked))
    }

    // input consolidation (P6-V24a, finding 039; consolidation spec §2)

    /// Plan an input consolidation: every coin a normal send could spend
    /// that is confirmed and holds less than `threshold_sats` is combined
    /// into one output per transaction (at most 600 inputs and 99,000
    /// bytes each, balanced), paying `destination`, in rounds. No key is
    /// used and nothing is signed or sent.
    ///
    /// `destination`: `None` = "Your first address" (receive index 0; a
    /// WIF-only wallet: its imported address). `Some(a)` must be one of
    /// this wallet's receive addresses or imported addresses. For "Unused
    /// address" pass [`Self::current_receive_address`]: the same address
    /// until it is paid, so it never runs into the 20-unused brake.
    ///
    /// A non-empty plan (`id: Some`) becomes the one pending plan: it
    /// replaces an earlier one and expires with the draft TTL (10
    /// minutes); a lock drops it. An empty plan says why in `empty` and
    /// stores nothing.
    ///
    /// Errors: `NoWallet`; `WalletLocked` (also a watch-only wallet);
    /// `Other("Enter an amount above zero.")`; `Other("Choose one of this
    /// wallet's own addresses.")`; the fee-rate texts of `draft_send`;
    /// `Other("An input consolidation is already running.")`;
    /// `StillSyncing` while a sync this process started has not settled
    /// (P6-X61: the latest sync below its target or an uncovered range, the
    /// onboarding screens' gate; before any sync, as in the CLI's one-shot
    /// `consolidate`, the stored state is used) or while the saved
    /// first-scan-pending flag is set (P6-X77).
    pub async fn plan_consolidation(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate_sats_per_vb: Option<u32>,
    ) -> Result<ConsolidationPlan, CoreError> {
        crate::core::with_runtime(|rt| {
            crate::consolidate::plan(rt, threshold_sats, destination, fee_rate_sats_per_vb, false)
        })
    }

    /// Plan a consolidation with the Dust list's "include dust" toggle ON
    /// (P6-X81): frozen dust coins join round 1 alongside the normal coins.
    /// Off by default — `plan_consolidation` never holds frozen coins.
    /// Privacy: spending dust with real coins links the addresses.
    pub async fn plan_consolidation_including_dust(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate_sats_per_vb: Option<u32>,
    ) -> Result<ConsolidationPlan, CoreError> {
        crate::core::with_runtime(|rt| {
            crate::consolidate::plan(rt, threshold_sats, destination, fee_rate_sats_per_vb, true)
        })
    }

    /// Confirm the pending plan with the password: sign and check every
    /// transaction of ROUND 1 now, inside one spending window, then hand
    /// them to the run. A run is one round (P6-X44, the owner, 11-26): a later
    /// round of the plan is information only and is never signed or sent;
    /// when `rounds.len() > 1` the caller tells the user to run again once
    /// a block has confirmed. The password rule is [`Self::confirm`]'s (a
    /// wrong password, a missing code or a closed window keeps the plan);
    /// a wallet with two-step unlock confirms through
    /// [`Self::confirm_consolidation_unlocked`].
    ///
    /// Before signing, every round-1 coin must still be spendable and
    /// confirmed, else `Other("The coins changed since this plan was made.
    /// Nothing was sent. Review it again.")`. Every signed transaction is
    /// checked against the plan (one output to the destination, the planned
    /// value and fee, under the size limit) before it is kept. Any failure
    /// after the plan was taken drops it and signs nothing further; nothing
    /// is ever broadcast by this call. After it returns, the run holds
    /// signed transactions only: a lock does not stop it.
    ///
    /// Errors: as `confirm` (`WrongPassword`, `SecondFactor*`,
    /// `SpendingWindowClosed`, `WalletLocked`, `NoWallet`, the broadcaster
    /// text); `UnknownDraft` for an unknown, expired or replaced plan;
    /// `Other("An input consolidation is already running.")`; the coins
    /// text above; `CollateralLocked` for a round-1 coin locked after the
    /// plan (the re-check asks the lock before anything is signed);
    /// `TxTooLarge` or a draft-mismatch text from the last
    /// check.
    pub async fn confirm_consolidation(
        &self,
        plan: PlanId,
        password: SecretString,
    ) -> Result<RunId, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        let signing = crate::core::with_runtime(|rt| {
            rt.authorize_legacy_confirm(&pw)?;
            crate::consolidate::confirm_begin(rt, plan)
        })?;
        crate::consolidate::confirm_finish(signing)
    }

    /// Confirm the pending plan of an unlocked wallet, with no password:
    /// [`Self::confirm_unlocked`]'s rule (unlocked, else `WalletLocked`;
    /// the plan known, else `UnknownDraft`; "Ask again before sending" off
    /// or the spending window open, else `SpendingWindowClosed` and the
    /// plan is kept). Otherwise as [`Self::confirm_consolidation`].
    pub async fn confirm_consolidation_unlocked(&self, plan: PlanId) -> Result<RunId, CoreError> {
        let signing = crate::core::with_runtime(|rt| crate::consolidate::confirm_begin(rt, plan))?;
        crate::consolidate::confirm_finish(signing)
    }

    /// The running or the last run of this Core (`None` before the first
    /// confirm, and after a restart: nothing of a run is on disk).
    pub async fn consolidation_status(&self) -> Option<ConsolidationStatus> {
        crate::core::with_runtime(|rt| Ok(crate::consolidate::status(rt)))
            .ok()
            .flatten()
    }

    /// Stop the run: every transaction not sent yet is dropped (sent ones
    /// stay sent). Idempotent; `Ok` when nothing runs.
    pub async fn stop_consolidation(&self) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| {
            crate::consolidate::stop(rt);
            Ok(())
        })
    }

    /// Test support (P6-V24a): the signed transactions of the current run,
    /// in sending order. Public data only (signed transactions hold no
    /// secret); no production caller.
    #[doc(hidden)]
    pub async fn consolidation_signed_txs(&self) -> Vec<rl_primitives::tx::RawTx> {
        crate::core::with_runtime(|rt| Ok(crate::consolidate::signed_txs(rt))).unwrap_or_default()
    }

    // settings

    /// Persist wallet settings.
    ///
    /// Row 574 (P3-B4-1): the fee rate lands on the shared
    /// `settings/fee_rate` key `draft_send` reads (`None` clears it, so the
    /// MINIMUM preset applies again); `paranoid` on `settings/paranoid`.
    pub async fn set_settings(&self, s: Settings) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| crate::queries::set_settings(rt, &s))
    }

    /// The wallet's persisted settings (fee rate, paranoid, services) —
    /// the read-modify-write half of a CLI `services set` (P4-B4-2).
    pub async fn settings(&self) -> Result<Settings, CoreError> {
        self.persisted_settings()
    }

    // outbound services (PLAN §6.10; P4-B4-2)

    /// The RTM price in the wallet's fiat currency (decision 1: CoinGecko
    /// simple-price, cached 5 minutes). `None` when the toggle is off,
    /// the wallet has none, or the check failed — the UI shows "—".
    pub async fn fiat_price(&self) -> Option<FiatPrice> {
        let settings = match self.persisted_settings() {
            Ok(s) => s.services,
            Err(_) => return None,
        };
        let mut slot = self.services.lock().await;
        if !slot.as_ref().is_some_and(|c| *c.settings() == settings) {
            match self.build_service_client(&settings) {
                Ok(c) => *slot = Some(c),
                Err(_) => return None,
            }
        }
        let client = match slot.as_ref() {
            Some(c) => c,
            None => return None,
        };
        client.price().await
    }

    /// The latest Raptor Lite release (decision 2: GitHub Releases, at
    /// most once a day, cached). `None` when the toggle is off or the
    /// check failed. Metadata only — nothing is ever downloaded.
    pub async fn update_info(&self) -> Option<UpdateInfo> {
        let settings = match self.persisted_settings() {
            Ok(s) => s.services,
            Err(_) => return None,
        };
        let mut slot = self.services.lock().await;
        if !slot.as_ref().is_some_and(|c| *c.settings() == settings) {
            match self.build_service_client(&settings) {
                Ok(c) => *slot = Some(c),
                Err(_) => return None,
            }
        }
        let client = match slot.as_ref() {
            Some(c) => c,
            None => return None,
        };
        client.update_info(env!("CARGO_PKG_VERSION")).await
    }

    /// The asset's IPFS preview (decision 3). Flow: previews off →
    /// [`PreviewResult::Disabled`] (no network); the creating tx's
    /// `referenceHash` must parse as a CID (else [`CoreError::NotACid`]);
    /// `ask` → [`PreviewResult::NeedsConsent`] (before any network);
    /// `on` → fetch through the configured gateway (raster only,
    /// ≤ 2 MiB, ≤ 2048 px per side) → [`PreviewResult::Image`].
    pub async fn asset_preview(&self, asset_id: &str) -> Result<PreviewResult, CoreError> {
        let settings = self.persisted_settings()?.services;
        if settings.ipfs_previews == IpfsPreviews::Off {
            return Ok(PreviewResult::Disabled);
        }
        let reference_hash = self.asset_reference_hash(asset_id)?;
        let cid = rl_services::Cid::parse(&reference_hash)
            .map_err(|_| CoreError::NotACid(reference_hash.clone()))?;
        if settings.ipfs_previews == IpfsPreviews::Ask {
            return Ok(PreviewResult::NeedsConsent);
        }
        let mut slot = self.services.lock().await;
        if !slot.as_ref().is_some_and(|c| *c.settings() == settings) {
            *slot = Some(self.build_service_client(&settings)?);
        }
        let Some(client) = slot.as_ref() else {
            return Err(CoreError::Other("service client not built".into()));
        };
        let image = client
            .fetch_preview(cid.as_str())
            .await
            .map_err(|e| CoreError::Service(e.to_string()))?;
        Ok(PreviewResult::Image(image))
    }

    // service internals (P4-B4-2)

    /// Build the outbound service client from the wallet's toggles (the
    /// SOCKS5 proxy from `CoreConfig`, the test-endpoint seam when set,
    /// default production endpoints otherwise).
    fn build_service_client(
        &self,
        settings: &ServicesSettings,
    ) -> Result<rl_services::ServiceClient, CoreError> {
        rl_services::ServiceClient::with_endpoints(
            self.socks5.clone(),
            settings.clone(),
            self.endpoints.clone().unwrap_or_default(),
        )
        .map_err(|e| CoreError::Service(e.to_string()))
    }

    /// The persisted settings (fee rate, paranoid, services) — read per
    /// call from the wallet's shared `settings` table (absent = the
    /// defaults; a corrupt boolean fails closed, an unparseable previews
    /// policy falls back to `ask`).
    fn persisted_settings(&self) -> Result<Settings, CoreError> {
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            let get = |key: &str| -> Result<Option<String>, CoreError> {
                db.settings_get(key).map_err(crate::core::map_store)
            };
            let fee = match get(crate::send::FEE_RATE_KEY)? {
                None => None,
                Some(v) if v.is_empty() => None,
                Some(v) => v.parse::<u32>().ok().map(Some).ok_or_else(|| {
                    CoreError::Other(format!("corrupt {} setting", crate::send::FEE_RATE_KEY))
                })?,
            };
            let paranoid = match get(crate::queries::PARANOID_KEY)? {
                None => false,
                Some(v) if v == "1" => true,
                Some(v) if v == "0" => false,
                Some(other) => {
                    return Err(CoreError::Other(format!(
                        "corrupt {} setting: {other:?}",
                        crate::queries::PARANOID_KEY
                    )));
                }
            };
            let mut sv = ServicesSettings::default();
            if let Some(v) = get(crate::queries::SERVICE_FIAT_PRICE_KEY)? {
                sv.fiat_price = match v.as_str() {
                    "1" => true,
                    "0" => false,
                    other => {
                        return Err(CoreError::Other(format!(
                            "corrupt {} setting: {other:?}",
                            crate::queries::SERVICE_FIAT_PRICE_KEY
                        )));
                    }
                };
            }
            if let Some(v) = get(crate::queries::SERVICE_FIAT_CURRENCY_KEY)? {
                sv.fiat_currency = v;
            }
            if let Some(v) = get(crate::queries::SERVICE_UPDATE_CHECK_KEY)? {
                sv.update_check = match v.as_str() {
                    "1" => true,
                    "0" => false,
                    other => {
                        return Err(CoreError::Other(format!(
                            "corrupt {} setting: {other:?}",
                            crate::queries::SERVICE_UPDATE_CHECK_KEY
                        )));
                    }
                };
            }
            if let Some(v) = get(crate::queries::SERVICE_IPFS_PREVIEWS_KEY)? {
                sv.ipfs_previews = IpfsPreviews::parse(&v).unwrap_or(IpfsPreviews::Ask);
            }
            if let Some(v) = get(crate::queries::SERVICE_IPFS_GATEWAY_KEY)? {
                sv.ipfs_gateway = v;
            }
            Ok(Settings {
                fee_rate_sats_per_vb: fee,
                paranoid,
                services: sv,
            })
        })
    }

    /// The `referenceHash` of the asset's **verified** metadata (P5-A4-F1,
    /// spec 06): the resolver's ladder stores the proven NewAsset payload —
    /// including its `referenceHash` — in the wallet database, and it runs
    /// for every held asset, so an asset this wallet RECEIVED gets a
    /// preview too (per spec 06 the ledger holds the creating tx only for
    /// assets this wallet created, which made the old ledger decode fail
    /// for any received asset). Only a `Verified` row yields a hash: an
    /// unverified (or missing) row returns `""` — the SAME no-preview route
    /// as a verified row whose hash is empty (regtest NewAssets carry
    /// none), i.e. the existing `NotACid` path in [`Core::asset_preview`],
    /// no new error (P5-A4-F2: the earlier `Other` error mapped to the GUI
    /// "Preview failed." card instead of the calm "No preview.").
    fn asset_reference_hash(&self, asset_id: &str) -> Result<String, CoreError> {
        let _ = Txid::from_display_hex(asset_id)
            .map_err(|e| CoreError::Other(format!("not a txid: {e}")))?;
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            let row = crate::asset_meta::cache_get(db.conn(), asset_id)
                .map_err(|e| CoreError::Io(e.to_string()))?;
            match row {
                Some(meta) if meta.source == crate::asset_meta::MetaSource::Verified => {
                    Ok(meta.reference_hash.unwrap_or_default())
                }
                // No row at all, or a rung weaker than proven: `""` takes
                // the same `NotACid` → no-preview route as a verified row
                // without a hash (P5-A4-F2: the old `Other` error mapped
                // to "Preview failed." for a freshly received asset; no
                // new CoreError variant).
                _ => Ok(String::new()),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// P6-V23 (finding 065 part A; the owner, 11-22 and 11-24): the encrypted
// wallet-file backup and its restore. Additive contract change.

/// What [`Core::backup_wallet`] wrote. No path (finding 065: paths stay
/// out of logs, events and errors; the caller knows where it asked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupInfo {
    /// Bytes written to the backup file (the whole file).
    pub bytes: u64,
    /// The name of the wallet that was backed up.
    pub wallet_name: String,
}

impl Core {
    /// Back up the open wallet to a new file at `dest` (finding 065 A).
    ///
    /// Asks the password, and the code when two-step unlock is on, every
    /// time — also while the wallet is unlocked and inside an open
    /// spending window — in the order and with the errors of
    /// [`Self::export_words_with_code`]. Before that, a `dest` inside the
    /// data folder, or the wallets / chain folder, also when linked
    /// elsewhere, is `BackupInDataFolder` (fail closed: a folder that
    /// can't be resolved counts as inside; P6-X29, P6-X43; the rule is
    /// [`crate::in_data_folder`]) and a `dest` that
    /// already exists is `BackupFileExists` (no password is judged and no
    /// code is used up for a file that cannot be written).
    ///
    /// The file is the store's backup envelope, format version 2 (magic,
    /// version, KDF cost and salt, a password check, length, a snapshot of
    /// the wallet database, and an HMAC-SHA-256 over the whole file keyed
    /// from the wallet password; ADR-0005, P6-X02): a file that was changed
    /// does not restore. The vault in
    /// it stays encrypted under the wallet password, but the addresses,
    /// labels, history and the account xpub in it are plain, so the file
    /// is private. It is written new, never over an existing file: a
    /// temporary file in the same folder, owner-only (0600) on Unix from
    /// creation, flushed, then moved to `dest` without replacing anything.
    /// On any error nothing is left at `dest` and no temporary file stays.
    /// A watch-only wallet can be backed up too (its file holds no key).
    pub async fn backup_wallet(
        &self,
        dest: PathBuf,
        password: SecretString,
        code: Option<SecretString>,
    ) -> Result<BackupInfo, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| {
            rt.backup_wallet(&dest, &pw, code.as_ref().map(|c| c.as_str()))
        })
    }

    /// Restore a backup file made by [`Self::backup_wallet`] as the new
    /// wallet `name` (finding 065 A; the owner, 11-24).
    ///
    /// In order: the file is read bounded (a regular file under the
    /// store's size cap) and its envelope is authenticated with the
    /// password (magic, version, length, the KDF cost's bounds, then the
    /// password check, then the HMAC over the whole file) before any byte
    /// is written and before the database image is opened — a file that is
    /// no backup, or was changed or damaged, is `BackupDamaged`; a newer
    /// file format `BackupTooNew`; format version 1 (test builds only, not
    /// authenticated) `BackupOldFormat`; a wrong password `WrongPassword`.
    /// The structural checks come first, so for an edited header (rl-store
    /// `backup` v2 layout): a changed magic (bytes 0..8), a version of 0, a
    /// payload length (bytes 72..80) that no longer matches the file, or a
    /// KDF cost moved outside its bounds is `BackupDamaged`; a version of 1
    /// is `BackupOldFormat` and above 2 `BackupTooNew`; any other change to
    /// the fields the password check covers or holds (the KDF cost, the
    /// salt and the check itself, bytes 12..72) reads as `WrongPassword`,
    /// since neither tag can tell it from a wrong password; a change after
    /// the header (the payload or the file MAC) is `BackupDamaged`. `name`
    /// must be a valid wallet name; a wallet schema newer than this build is
    /// `BackupTooNew`; the password must also open the backup's vault
    /// (`WrongPassword` otherwise; the code is not asked here); a wallet
    /// this data folder already has is `WalletAlreadyHere`; a taken name,
    /// or any other wallet already in the folder (one wallet per data
    /// folder), is refused. Only then is the wallet placed under
    /// `wallets/` (the WAL-sidecar rule applied) and opened with its
    /// migrations. On any refusal no wallet is left behind.
    ///
    /// The wallet comes up **locked**: the normal unlock follows, and asks
    /// the code when two-step unlock is on in the backup. It then syncs
    /// from its stored scan height like any wallet that was already here:
    /// the first scan covers only the blocks after the backup was made.
    pub async fn restore_backup(
        &self,
        src: PathBuf,
        name: String,
        password: SecretString,
    ) -> Result<WalletInfo, CoreError> {
        let pw = Zeroizing::new(password.as_bytes().to_vec());
        crate::core::with_runtime(|rt| rt.restore_backup(&src, &name, &pw))
    }
}

// ---------------------------------------------------------------------------
// P6-X80 (the v1.1 design from the pass C review, the owner, 11-26; rc.2 card
// 11-27): an old backup's unconfirmed own sends are not re-sent silently.
// Additive contract change.

/// The unconfirmed own sends a restored backup brought back that were made
/// 48 h or more before the restore, held back until the user answers
/// ([`Core::held_sends`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldSends {
    /// How many of them are still unconfirmed.
    pub count: u32,
    /// When the oldest of them was made (unix seconds).
    pub since: i64,
}

impl Core {
    /// The question a restored OLD backup leaves (P6-X80): `Some` while the
    /// backup's unconfirmed own sends made 48 h or more before the restore
    /// wait for the user's answer and at least one of them is still
    /// unconfirmed. They may have been dropped already on the copy the
    /// backup came from, and the user may have paid again since; until
    /// [`Self::answer_held_sends`] says "send again", the wallet does not
    /// re-send them (the default), and the 48 h rule waits for the answer
    /// too: they stay pending and their coins reserved, so the question is
    /// still there when the user unlocks. Younger sends in a backup are
    /// re-sent as before.
    /// `None` with nothing to ask; `NoWallet` without a wallet. Works while
    /// locked (no secret is read).
    pub async fn held_sends(&self) -> Result<Option<HeldSends>, CoreError> {
        crate::core::with_runtime(|rt| rt.held_sends())
    }

    /// Answer [`Self::held_sends`] (P6-X80). `send_again`: the held sends
    /// are re-sent from the next steady round, each with a fresh 48 h clock
    /// (as a send made now); this needs an unlocked wallet (`WalletLocked`
    /// otherwise). `false`: they are never re-sent by this wallet, also after
    /// a restart; the 48 h rule settles them (the next sweep drops one no
    /// peer relays and frees its coins). The question is gone either
    /// way. With nothing asked this is `Ok(())` and changes nothing.
    pub async fn answer_held_sends(&self, send_again: bool) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| rt.answer_held_sends(send_again))
    }
}

#[cfg(test)]
// P6-G07: the tests hold the crate-wide test guard across awaits on purpose
// (one runtime per process, so they run one at a time).
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::asset_meta::{CachedMeta, MetaSource, cache_upsert};
    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
    use rl_store::WalletDb;
    use rl_wallet::keys::{Keychain, Mnemonic};
    use rl_wallet::ledger::{Ledger, LedgerEvent};
    use std::path::{Path, PathBuf};

    /// P6-V00: every v1 error variant has a plain-words message — non-empty,
    /// no format braces, and no Debug output (no variant or field names).
    #[test]
    fn v1_error_messages_are_plain_words() {
        let mut errors: Vec<CoreError> = [
            PasswordProblem::Empty,
            PasswordProblem::AllWhitespace,
            PasswordProblem::TooShort,
            PasswordProblem::TooLong,
            PasswordProblem::NoUpper,
            PasswordProblem::NoLower,
            PasswordProblem::NoDigit,
            PasswordProblem::NoSpecial,
            PasswordProblem::Common,
            PasswordProblem::ContainsWalletName,
        ]
        .into_iter()
        .map(CoreError::WeakPassword)
        .collect();
        errors.extend([
            CoreError::AlreadyRunning,
            CoreError::TxTooLarge { coins: 700 },
            CoreError::FeeTooLow,
            CoreError::UniqueIdsNotHeld { ids: vec![3, 17] },
            CoreError::SecondFactorRequired,
            CoreError::SecondFactorWrong,
            CoreError::SecondFactorWait { seconds: 30 },
            CoreError::ClockOff,
            CoreError::SpendingWindowClosed,
            CoreError::WalletFileChanged,
            CoreError::StillSyncing,
            CoreError::FirstScanPending,
        ]);
        for e in &errors {
            let msg = e.to_string();
            let debug = format!("{e:?}");
            assert!(!msg.trim().is_empty(), "{debug}: empty message");
            assert!(!msg.contains(['{', '}']), "{debug}: braces in {msg:?}");
            assert_ne!(msg, debug, "{debug}: message is the Debug output");
            let name = debug
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default();
            assert!(!msg.contains(name), "{debug}: variant name in {msg:?}");
            for field in ["coins:", "ids:", "seconds:", "PasswordProblem"] {
                assert!(!msg.contains(field), "{debug}: Debug text in {msg:?}");
            }
        }
        assert_eq!(
            CoreError::WeakPassword(PasswordProblem::TooShort).to_string(),
            "The password needs at least 12 characters."
        );
        assert_eq!(
            CoreError::WeakPassword(PasswordProblem::Common).to_string(),
            "This password is too common. Choose another."
        );
        assert_eq!(
            CoreError::WeakPassword(PasswordProblem::ContainsWalletName).to_string(),
            "This password is too common. Choose another."
        );
        assert_eq!(
            CoreError::TxTooLarge { coins: 700 }.to_string(),
            "This wallet has too many small coins to send in one transaction."
        );
        assert_eq!(
            CoreError::UniqueIdsNotHeld { ids: vec![3, 17] }.to_string(),
            "This wallet does not hold unique ids #3, #17."
        );
    }

    /// P3-G-F2 helpers mirror `tests/send.rs` (a separate test crate, so
    /// its helpers are not importable here). Test helpers panic on failure
    /// (clippy.toml intent).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod f2 {
        use super::*;

        fn fresh_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let d =
                std::env::temp_dir().join(format!("rl-api-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        /// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
        fn ledger_path(data_dir: &Path) -> PathBuf {
            data_dir.join("regtest").join("wallets").join("w.sqlite")
        }

        /// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger
        /// without a node.
        fn synthetic_funding(addr: &Address, amount_sats: u64) -> RawTx {
            let h160 = match addr {
                Address::P2pkh(h) => *h,
                other => panic!("P2PKH-only test: {other:?}"),
            };
            let mut script = vec![0x76u8, 0xa9, 0x14];
            script.extend_from_slice(h160.as_bytes());
            script.push(0x88);
            script.push(0xac);
            RawTx {
                version: 1,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut {
                    value: amount_sats,
                    script,
                }],
                nlocktime: 0,
                extra_payload: vec![],
            }
        }

        /// Record `tx` in the wallet ledger as mined at `height` (plus a
        /// tip covering it) so coinselect can spend it.
        fn feed_ledger(data_dir: &Path, tx: &RawTx, height: u64, block_hash: Hash256) {
            let path = ledger_path(data_dir);
            let mut ledger = Ledger::open(&path, rl_primitives::network::Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: tx.clone(),
                    height,
                    block_hash,
                })
                .unwrap_or_else(|e| panic!("apply Mined: {e}"));
            ledger
                .apply(&LedgerEvent::Tip {
                    height,
                    pow_verified_through: height,
                    chainlocked_height: None,
                })
                .unwrap_or_else(|e| panic!("apply Tip: {e}"));
        }

        /// P6-V11 (Fable 015): three receive addresses — one paid and
        /// spent, one paid and unspent, one never paid. `used` is true,
        /// true, false; the own label is joined; newest index first; a
        /// change address never lists.
        #[tokio::test]
        async fn receive_addresses_lists_used_labels_newest_first() {
            let _g = crate::core::test_guard();
            let dir = fresh_dir("recvlist");
            let core = Core::start(CoreConfig {
                data_dir: dir.clone(),
                network: Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: vec![],
                paranoid: false,
            })
            .unwrap_or_else(|e| panic!("Core::start: {e}"));
            core.create_wallet(CreateWallet {
                name: "w".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                passphrase: None,
            })
            .await
            .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            let spent = core.receive_address(None).await; // index 0
            let unspent = core.receive_address(None).await; // index 1
            let never = core.receive_address(None).await; // index 2

            let fund_spent = synthetic_funding(&spent, 500_000_000);
            feed_ledger(&dir, &fund_spent, 100, Hash256::of(b"recv-b1"));
            let fund_unspent = synthetic_funding(&unspent, 250_000_000);
            // A distinct funding tx (another fake prevout) for the second.
            let mut fund_unspent = fund_unspent;
            fund_unspent.inputs[0].prev_out.vout = 1;
            feed_ledger(&dir, &fund_unspent, 101, Hash256::of(b"recv-b2"));
            // Spend the first address's coin to a foreign script.
            let spend = RawTx {
                version: 1,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: fund_spent.txid(),
                        vout: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut {
                    value: 400_000_000,
                    script: vec![0x6a],
                }],
                nlocktime: 0,
                extra_payload: vec![],
            };
            feed_ledger(&dir, &spend, 102, Hash256::of(b"recv-b3"));
            core.set_label(unspent.clone(), Some("Rent".into()), false)
                .await
                .unwrap_or_else(|e| panic!("set_label: {e}"));

            let rows = core
                .receive_addresses(0, 100)
                .await
                .unwrap_or_else(|e| panic!("receive_addresses: {e}"));
            let addrs: Vec<&Address> = rows.iter().map(|r| &r.address).collect();
            assert_eq!(addrs, vec![&never, &unspent, &spent], "newest index first");
            assert_eq!(
                rows.iter().map(|r| r.used).collect::<Vec<_>>(),
                vec![false, true, true],
                "used = ever received (a spent coin still counts)"
            );
            assert_eq!(rows[1].label.as_deref(), Some("Rent"), "label joined");
            assert_eq!(rows[0].label, None);
            assert_eq!(rows[1].received_sats, 250_000_000);
            assert_eq!(rows[2].received_sats, 500_000_000);
            assert_eq!(
                (rows[0].payments, rows[1].payments, rows[2].payments),
                (0, 1, 1)
            );
            assert_eq!(rows[0].last_used, None);
            assert_eq!(
                rows.iter().map(|r| r.index).collect::<Vec<_>>(),
                vec![2, 1, 0]
            );

            // Paging: offset/limit slice the same order.
            let page = core
                .receive_addresses(1, 1)
                .await
                .unwrap_or_else(|e| panic!("receive_addresses page: {e}"));
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].address, unspent);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn confirm_without_broadcaster_saves_nothing() {
            let _g = crate::core::test_guard();
            // P3-G-F2 decision 7: a confirm that cannot broadcast must not
            // sign and save anything — no change-address row, no internal
            // counter bump, and the draft survives the retry.
            let dir = fresh_dir("noinfo");
            let core = Core::start(CoreConfig {
                data_dir: dir.clone(),
                network: Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: vec![],
                paranoid: false,
            })
            .unwrap_or_else(|e| panic!("Core::start: {e}"));
            core.create_wallet(CreateWallet {
                name: "w".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                passphrase: None,
            })
            .await
            .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            let addr = core.receive_address(None).await;
            feed_ledger(
                &dir,
                &synthetic_funding(&addr, 1_000_000_000),
                100,
                Hash256::of(b"synthetic-block"),
            );
            let dest = core.receive_address(None).await;
            let draft = core
                .draft_send(SendRequest {
                    to: dest,
                    amount: SendAmount::Sats(1_000_000),
                    label: None,
                    fee_rate_sats_per_vb: None,
                    future: None,
                })
                .await
                .unwrap_or_else(|e| panic!("draft_send: {e}"));

            // No broadcaster wired: the typed error names --connect...
            let e = core
                .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
                "unexpected error: {e:?}"
            );

            // ...and nothing was saved: no change-address row, no internal
            // counter.
            let conn = rusqlite::Connection::open(ledger_path(&dir))
                .unwrap_or_else(|e| panic!("open ledger: {e}"));
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM addresses WHERE chain = 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                rows, 0,
                "no-broadcaster confirm must not persist a change address"
            );
            let counter: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'counter/0/internal'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            assert!(
                counter.is_none(),
                "no-broadcaster confirm must not bump the internal counter: {counter:?}"
            );

            // The draft survived: the retry fails on the broadcaster again,
            // not UnknownDraft.
            let e = core
                .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
                "draft should have survived the failed confirm: {e:?}"
            );

            core.shutdown().await;
        }
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod b42 {
        use super::*;
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::sync::Arc;

        /// A canned-response mock server (no network deps): one std thread
        /// accepts connections, routes by path prefix, records hit counts
        /// (the cache assertions read them). A route may declare a
        /// `Content-Length` larger than the body it sends (the oversize
        /// early-refuse path).
        type Route = (String, u16, Vec<u8>, Option<usize>);

        struct Mock {
            base: String,
            hits: Arc<std::sync::Mutex<HashMap<String, u32>>>,
        }

        impl Mock {
            fn hits(&self, path: &str) -> u32 {
                self.hits
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(path)
                    .copied()
                    .unwrap_or(0)
            }
        }

        fn mock_server(routes: Vec<Route>) -> Mock {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(std::sync::Mutex::new(HashMap::new()));
            let routes = Arc::new(routes);
            let hits_arc = hits.clone();
            std::thread::spawn(move || {
                loop {
                    let Ok((stream, _addr)) = listener.accept() else {
                        break;
                    };
                    let (routes, hits) = (Arc::clone(&routes), Arc::clone(&hits_arc));
                    std::thread::spawn(move || serve_one(stream, &routes, &hits));
                }
            });
            Mock {
                base: format!("http://{addr}"),
                hits,
            }
        }

        fn serve_one(
            stream: std::net::TcpStream,
            routes: &[Route],
            hits: &Arc<std::sync::Mutex<HashMap<String, u32>>>,
        ) {
            let mut sock = stream;
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => return,
                }
            }
            let request = String::from_utf8_lossy(&buf).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let key = match path.split_once('?') {
                Some((k, _)) => k.to_string(),
                None => path.to_string(),
            };
            *hits
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(key.clone())
                .or_insert(0) += 1;
            let (status, body, declared) = routes
                .iter()
                .find(|(prefix, _, _, _)| key.starts_with(prefix.as_str()))
                .map(|(_, s, b, d)| (*s, b.clone(), *d))
                .unwrap_or((404, b"not found".to_vec(), None));
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                declared.unwrap_or(body.len())
            )
            .into_bytes();
            out.extend_from_slice(&body);
            let _ = sock.write_all(&out);
        }

        /// The card's live-check vector (the owner's RAPTOR_LITE JPEG CIDv0).
        const CARD_CID: &str = "QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP";

        /// A minimal valid PNG (signature + IHDR): enough for the magic-byte
        /// detection and the header dimension read, no pixels.
        fn png_bytes(w: u32, h: u32) -> Vec<u8> {
            let mut b = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
            b.extend_from_slice(&4u32.to_be_bytes());
            b.extend_from_slice(b"IHDR");
            b.extend_from_slice(&w.to_be_bytes());
            b.extend_from_slice(&h.to_be_bytes());
            b.extend_from_slice(&[8, 2, 0, 0, 0]);
            b.extend_from_slice(&[0u8; 4]);
            b
        }

        fn fresh_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let d = std::env::temp_dir()
                .join(format!("rl-api-b42-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn ledger_path(data_dir: &Path) -> PathBuf {
            data_dir.join("regtest").join("wallets").join("w.sqlite")
        }

        /// Start the core against the mock endpoints, create the wallet,
        /// return the core and a receive address.
        async fn test_core(dir: &Path, ep: rl_services::Endpoints) -> (Core, Address) {
            let core = Core::start_with_endpoints(
                CoreConfig {
                    data_dir: dir.to_path_buf(),
                    network: Chain::Regtest,
                    peer_limit: 8,
                    socks5: None,
                    electrum_enabled: false,
                    electrum_servers: vec![],
                    paranoid: false,
                },
                ep,
            )
            .unwrap_or_else(|e| panic!("Core::start: {e}"));
            core.create_wallet(CreateWallet {
                name: "w".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                passphrase: None,
            })
            .await
            .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            let addr = core.receive_address(None).await;
            (core, addr)
        }

        fn endpoints(m: &Mock) -> rl_services::Endpoints {
            rl_services::Endpoints {
                coingecko_simple_price: format!("{}/simple/price", m.base),
                github_releases_latest: format!("{}/releases/latest", m.base),
            }
        }

        /// A synthetic type-8 asset-creation tx paying `addr` one satoshi:
        /// the CNewAssetTx head (nVersion name updatable unique
        /// maxMintCount decimalPoint) followed by the `referenceHash`
        /// varstring — the fields [`Core::asset_preview`] reads back.
        fn synthetic_asset_create(addr: &Address, reference_hash: &str) -> RawTx {
            let h160 = match addr {
                Address::P2pkh(h) => *h,
                other => panic!("P2PKH-only test: {other:?}"),
            };
            let mut script = vec![0x76u8, 0xa9, 0x14];
            script.extend_from_slice(h160.as_bytes());
            script.push(0x88);
            script.push(0xac);
            let mut payload = Vec::new();
            payload.extend_from_slice(&1u16.to_le_bytes());
            let name = b"A";
            payload.push(name.len() as u8);
            payload.extend_from_slice(name);
            payload.push(1); // updatable
            payload.push(0); // unique
            payload.extend_from_slice(&0u16.to_le_bytes());
            payload.push(0); // decimalPoint
            let rh = reference_hash.as_bytes();
            assert!(rh.len() < 0x80, "test CIDs fit one length byte");
            payload.push(rh.len() as u8);
            payload.extend_from_slice(rh);
            RawTx {
                version: 3,
                tx_type: 8,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut { value: 1, script }],
                nlocktime: 0,
                extra_payload: payload,
            }
        }

        /// Record the asset-create tx in the wallet ledger as mined (the
        /// `raw` row is what `asset_preview` reads).
        fn feed_asset_create(data_dir: &Path, tx: &RawTx) {
            let path = ledger_path(data_dir);
            let mut ledger = Ledger::open(&path, rl_primitives::network::Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: tx.clone(),
                    height: 100,
                    block_hash: Hash256::of(b"synthetic-block"),
                })
                .unwrap_or_else(|e| panic!("apply Mined: {e}"));
            ledger
                .apply(&LedgerEvent::Tip {
                    height: 100,
                    pow_verified_through: 100,
                    chainlocked_height: None,
                })
                .unwrap_or_else(|e| panic!("apply Tip: {e}"));
        }

        /// A started core with a wallet holding one asset whose creating
        /// tx carries `reference_hash`; returns (core, dir, asset_id) —
        /// the id is the create txid in display form (spec 06). The ledger
        /// feed models an own-created asset's ledger row; P5-A4-F1 reads
        /// the resolver's `Verified` metadata row instead — the fixture
        /// writes it too (rung 2 writes one for every proven asset, own-
        /// created included).
        async fn preview_core(
            mock: &Mock,
            tag: &str,
            reference_hash: &str,
        ) -> (Core, PathBuf, String) {
            let dir = fresh_dir(tag);
            let (core, addr) = test_core(&dir, endpoints(mock)).await;
            let tx = synthetic_asset_create(&addr, reference_hash);
            feed_asset_create(&dir, &tx);
            let id = tx.txid().to_display_hex();
            meta_row(&dir, &id, reference_hash, MetaSource::Verified);
            (core, dir, id)
        }

        /// Insert the resolver's cached metadata row (the `asset_meta`
        /// table — the rung-1 store `Core::asset_reference_hash` reads)
        /// for `asset_id` at `source`, carrying `reference_hash` (an empty
        /// string stores as "no hash", like the ladder does).
        fn meta_row(dir: &Path, asset_id: &str, reference_hash: &str, source: MetaSource) {
            let db = WalletDb::open(ledger_path(dir)).unwrap_or_else(|e| panic!("open db: {e}"));
            cache_upsert(
                db.conn(),
                &CachedMeta {
                    asset_id: asset_id.into(),
                    name: "A".into(),
                    decimals: Some(0),
                    unique: false,
                    reference_hash: (!reference_hash.is_empty()).then_some(reference_hash.into()),
                    source,
                },
            )
            .unwrap_or_else(|e| panic!("cache_upsert: {e}"));
        }

        /// P5-A4-F1: a started core whose wallet has NO creating tx in the
        /// ledger (a RECEIVED asset — spec 06 keeps that only for own-
        /// created ones) but a metadata row at `source` carrying
        /// `reference_hash`. Same shape as `preview_core` minus the
        /// ledger feed.
        async fn preview_meta_only(
            mock: &Mock,
            tag: &str,
            reference_hash: &str,
            source: MetaSource,
        ) -> (Core, PathBuf, String) {
            let dir = fresh_dir(tag);
            let (core, addr) = test_core(&dir, endpoints(mock)).await;
            let id = synthetic_asset_create(&addr, reference_hash)
                .txid()
                .to_display_hex();
            meta_row(&dir, &id, reference_hash, source);
            (core, dir, id)
        }

        /// Previews on + the gateway pointed at the mock (read-modify-write
        /// through the real settings round trip).
        async fn enable_previews(core: &Core, mock: &Mock) {
            let mut s = core.settings().await.expect("settings");
            s.services.ipfs_previews = IpfsPreviews::On;
            s.services.ipfs_gateway = mock.base.clone();
            core.set_settings(s).await.expect("set_settings");
        }

        #[tokio::test]
        async fn price_is_fetched_once_then_cached() {
            let _g = crate::core::test_guard();
            let mock = mock_server(vec![
                (
                    "/simple/price".to_string(),
                    200,
                    br#"{"raptoreum":{"usd":0.25}}"#.to_vec(),
                    None,
                ),
                ("/releases/latest".to_string(), 200, b"{}".to_vec(), None),
            ]);
            let (core, _addr) = test_core(&fresh_dir("price"), endpoints(&mock)).await;
            let p1 = core.fiat_price().await;
            let p2 = core.fiat_price().await;
            assert_eq!(p1, p2);
            assert_eq!(p1.as_ref().map(|p| p.price), Some(0.25));
            assert_eq!(p1.as_ref().map(|p| p.currency.as_str()), Some("usd"));
            assert_eq!(
                mock.hits("/simple/price"),
                1,
                "the second read must come from the 5-minute cache"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn price_toggle_off_fetches_nothing() {
            let _g = crate::core::test_guard();
            let mock = mock_server(vec![(
                "/simple/price".to_string(),
                200,
                br#"{"raptoreum":{"usd":0.25}}"#.to_vec(),
                None,
            )]);
            let (core, _addr) = test_core(&fresh_dir("priceoff"), endpoints(&mock)).await;
            let mut s = core.settings().await.expect("settings");
            assert!(s.services.fiat_price, "default: price on");
            s.services.fiat_price = false;
            core.set_settings(s).await.expect("set_settings");
            assert!(core.fiat_price().await.is_none());
            assert_eq!(
                mock.hits("/simple/price"),
                0,
                "a disabled service must not touch the network"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn update_check_reports_latest_release_and_caches() {
            let _g = crate::core::test_guard();
            // P4F-9: the release-notes link only survives if it points at
            // the verified repo — the fixture uses the pinned prefix.
            let mock = mock_server(vec![
                ("/releases/latest".to_string(),
                 200,
                 br#"{"tag_name":"v9.9.9","html_url":"https://github.com/Vibin6up/raptor-lite/releases/tag/v9.9.9"}"#
                     .to_vec(),
                 None),
                ("/simple/price".to_string(), 200, b"{}".to_vec(), None),
            ]);
            let (core, _addr) = test_core(&fresh_dir("update"), endpoints(&mock)).await;
            let u1 = core.update_info().await;
            let u2 = core.update_info().await;
            assert_eq!(u1, u2);
            let Some(u) = u1 else {
                panic!("update check should succeed");
            };
            assert_eq!(u.tag, "v9.9.9");
            assert_eq!(
                u.url,
                "https://github.com/Vibin6up/raptor-lite/releases/tag/v9.9.9"
            );
            let build = env!("CARGO_PKG_VERSION");
            assert_eq!(u.newer, rl_services::release_is_newer("v9.9.9", build));
            assert_eq!(
                mock.hits("/releases/latest"),
                1,
                "the daily cache allows at most one attempt"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_ask_returns_needs_consent_before_any_fetch() {
            let _g = crate::core::test_guard();
            let mock = mock_server(vec![(
                format!("/{CARD_CID}"),
                200,
                png_bytes(640, 480),
                None,
            )]);
            let (core, _dir, asset_id) = preview_core(&mock, "ask", CARD_CID).await;
            let r = core.asset_preview(&asset_id).await.expect("asset_preview");
            assert_eq!(r, PreviewResult::NeedsConsent);
            assert_eq!(
                mock.hits(&format!("/{CARD_CID}")),
                0,
                "ask mode must not fetch before consent"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_refuses_a_reference_hash_that_is_not_a_cid() {
            let _g = crate::core::test_guard();
            let mock = mock_server(Vec::new());
            let (core, _dir, asset_id) = preview_core(&mock, "notacid", "not-a-cid").await;
            let e = core
                .asset_preview(&asset_id)
                .await
                .expect_err("a non-CID referenceHash must fail");
            assert!(
                matches!(&e, CoreError::NotACid(h) if h == "not-a-cid"),
                "unexpected error: {e:?}"
            );
            core.shutdown().await;
        }

        // P5-A4-F1: the reference hash comes from the VERIFIED metadata
        // row, not the ledger — a received asset (no creating tx in the
        // ledger, spec 06) previews as well as an own-created one.
        #[tokio::test]
        async fn preview_verified_metadata_without_a_ledger_create_allows_consent() {
            let _g = crate::core::test_guard();
            // Default `ipfs_previews` is `ask`. RED on pre-F1 main: the
            // ledger decode had no creating tx for this asset and errored
            // before the consent check.
            let mock = mock_server(vec![(
                format!("/{CARD_CID}"),
                200,
                png_bytes(640, 480),
                None,
            )]);
            let (core, _dir, asset_id) =
                preview_meta_only(&mock, "metaverified", CARD_CID, MetaSource::Verified).await;
            let r = core.asset_preview(&asset_id).await.expect("asset_preview");
            assert_eq!(r, PreviewResult::NeedsConsent);
            assert_eq!(
                mock.hits(&format!("/{CARD_CID}")),
                0,
                "ask mode must not fetch before consent"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_unverified_metadata_gives_no_preview_and_fetches_nothing() {
            let _g = crate::core::test_guard();
            // Previews ON + gateway pointed at the mock: a CID carried by
            // an UNVERIFIED row must not be fetched — the row yields `""`,
            // the same `NotACid` → no-preview route as the empty-hash
            // verified row (P5-A4-F2: the old `Other` error mapped to the
            // GUI "Preview failed." card).
            let mock = mock_server(vec![(
                format!("/{CARD_CID}"),
                200,
                png_bytes(640, 480),
                None,
            )]);
            let (core, _dir, asset_id) =
                preview_meta_only(&mock, "metaunverified", CARD_CID, MetaSource::Unverified).await;
            enable_previews(&core, &mock).await;
            let e = core
                .asset_preview(&asset_id)
                .await
                .expect_err("an unverified row must give no preview");
            assert!(
                matches!(&e, CoreError::NotACid(h) if h.is_empty()),
                "an unverified row yields the empty hash, never a fetch: {e:?}"
            );
            assert_eq!(
                mock.hits(&format!("/{CARD_CID}")),
                0,
                "a CID from unverified metadata is never fetched"
            );
            core.shutdown().await;
        }

        /// P5-A4-F2: NO row at all (a freshly received asset whose resolver
        /// has cached nothing): the same `""` → `NotACid` route.
        #[tokio::test]
        async fn preview_missing_metadata_gives_no_preview() {
            let _g = crate::core::test_guard();
            let mock = mock_server(Vec::new());
            let dir = fresh_dir("metamissing");
            let (core, _addr) = test_core(&dir, endpoints(&mock)).await;
            let id = format!("dead{}", "0".repeat(60));
            let e = core
                .asset_preview(&id)
                .await
                .expect_err("a missing row must give no preview");
            assert!(
                matches!(&e, CoreError::NotACid(h) if h.is_empty()),
                "a missing row yields the empty hash: {e:?}"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_verified_metadata_with_an_empty_hash_is_not_a_cid() {
            let _g = crate::core::test_guard();
            // Regtest NewAssets carry an empty referenceHash: the verified
            // row yields "", the CID parse refuses it — the existing
            // `NotACid` path (the screen's "No preview").
            let mock = mock_server(Vec::new());
            let (core, _dir, asset_id) =
                preview_meta_only(&mock, "metaempty", "", MetaSource::Verified).await;
            let e = core
                .asset_preview(&asset_id)
                .await
                .expect_err("an empty referenceHash is not a CID");
            assert!(
                matches!(&e, CoreError::NotACid(h) if h.is_empty()),
                "unexpected error: {e:?}"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_off_returns_disabled_without_fetching() {
            let _g = crate::core::test_guard();
            let mock = mock_server(vec![(
                format!("/{CARD_CID}"),
                200,
                png_bytes(640, 480),
                None,
            )]);
            let (core, _dir, asset_id) = preview_core(&mock, "off", CARD_CID).await;
            let mut s = core.settings().await.expect("settings");
            s.services.ipfs_previews = IpfsPreviews::Off;
            core.set_settings(s).await.expect("set_settings");
            assert_eq!(
                core.asset_preview(&asset_id).await.expect("preview"),
                PreviewResult::Disabled
            );
            assert_eq!(mock.hits(&format!("/{CARD_CID}")), 0);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_on_fetches_the_validated_raster() {
            let _g = crate::core::test_guard();
            let body = png_bytes(640, 480);
            let mock = mock_server(vec![(format!("/{CARD_CID}"), 200, body.clone(), None)]);
            let (core, _dir, asset_id) = preview_core(&mock, "on", CARD_CID).await;
            enable_previews(&core, &mock).await;
            match core.asset_preview(&asset_id).await.expect("preview") {
                PreviewResult::Image(img) => {
                    assert_eq!(img.format, rl_services::ImageFormat::Png);
                    assert_eq!((img.width, img.height), (640, 480));
                    assert_eq!(img.bytes, body);
                }
                other => panic!("expected an image, got {other:?}"),
            }
            assert_eq!(mock.hits(&format!("/{CARD_CID}")), 1);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_refuses_svg_even_with_a_valid_cid() {
            let _g = crate::core::test_guard();
            // CIDv1 (base32, sha2-256 multihash of 32 zero bytes).
            let svg_cid = "baejcaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let mock = mock_server(vec![(
                format!("/{svg_cid}"),
                200,
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
                None,
            )]);
            let (core, _dir, asset_id) = preview_core(&mock, "svg", svg_cid).await;
            enable_previews(&core, &mock).await;
            let e = core
                .asset_preview(&asset_id)
                .await
                .expect_err("SVG must be refused");
            assert!(
                matches!(&e, CoreError::Service(m) if m.contains("not a raster image")),
                "unexpected error: {e:?}"
            );
            core.shutdown().await;
        }

        #[tokio::test]
        async fn preview_refuses_a_declared_oversize_body() {
            let _g = crate::core::test_guard();
            // CIDv1 (base32, sha2-256 multihash of 32 0xAA bytes).
            let big_cid = "baejcbkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvk";
            let mock = mock_server(vec![(
                format!("/{big_cid}"),
                200,
                vec![0u8; 16],
                Some(rl_services::MAX_PREVIEW_BYTES + 1),
            )]);
            let (core, _dir, asset_id) = preview_core(&mock, "oversize", big_cid).await;
            enable_previews(&core, &mock).await;
            let e = core
                .asset_preview(&asset_id)
                .await
                .expect_err("an oversize preview must be refused");
            assert!(
                matches!(&e, CoreError::Service(m) if m.contains("too large")),
                "unexpected error: {e:?}"
            );
            core.shutdown().await;
        }
    }

    #[test]
    fn core_error_display_never_leaks_secrets() {
        assert_eq!(CoreError::WalletLocked.to_string(), "wallet is locked");
        assert_eq!(
            CoreError::InsufficientFunds {
                required_sats: 1000,
                available_sats: 400
            }
            .to_string(),
            "insufficient funds: need 1000, have 400"
        );
        assert!(
            CoreError::WrongPassword
                .to_string()
                .contains("wrong password")
        );
    }

    #[test]
    fn snapshot_shape_covers_balances_sync_tip_peers() {
        let s = Snapshot {
            balances: Balances {
                confirmed_sats: 1,
                unconfirmed_sats: 2,
                future_locked_sats: 3,
                maturing_sats: 4,
            },
            sync: SyncProgress {
                phase: SyncPhase::Headers,
                height: 100,
                target_height: 200,
                peers: 8,
                eta_secs: Some(60),
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            },
            tip_height: 200,
            tip_hash: BlockHash::ZERO,
            tip_chainlocked: true,
            peers: PeerSummary {
                connected: 8,
                limit: 8,
                distinct_subnets: 4,
            },
        };
        assert!(s.tip_chainlocked);
        assert_eq!(s.balances.future_locked_sats, 3);
        assert_eq!(s.balances.maturing_sats, 4);
        assert_eq!(s, s.clone());
    }

    #[test]
    fn event_variants_match_plan_47() {
        let events = [
            Event::Sync(SyncProgress {
                phase: SyncPhase::Idle,
                height: 0,
                target_height: 1,
                peers: 0,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            Event::Tip {
                height: 7,
                hash: BlockHash::ZERO,
                chainlocked: false,
                agreed: true,
            },
            Event::TxChanged(TxSummary {
                txid: Txid::ZERO,
                height: None,
                timestamp: 0,
                status: TxStatus::Unconfirmed,
                net_sats: 0,
                label: None,
                instant_locked: false,
                consolidation: false,
                issue: None,
                reward: None,
                kind: TxKind::Rtm,
            }),
            Event::BalanceChanged(Balances::default()),
            Event::PeersChanged(PeerSummary {
                connected: 0,
                limit: 8,
                distinct_subnets: 0,
            }),
            Event::Warning(CoreWarning::LowPeers(1)),
        ];
        for e in &events {
            assert_eq!(e, &e.clone());
        }
    }

    /// P6-X61 C1: the run-again warning after a run that sent something.
    /// Later rounds: yes. A one-round plan: only when the unconfirmed coins
    /// worth moving plus this run's outputs still under the threshold
    /// number two or more — a lone unconfirmed coin is nothing to combine
    /// (the old rule warned on any count above zero); none at all, no
    /// warning, whatever is left past the cap (that is C2's own line).
    #[test]
    fn the_run_again_warning_needs_two_inputs_for_a_next_run() {
        let plan = |rounds: usize, unconfirmed: u32, under: u32, left: u32| ConsolidationPlan {
            id: Some(PlanId(1)),
            threshold_sats: 200 * 100_000_000,
            destination: Address::p2pkh(rl_primitives::hash::Hash160::from_stored([7; 20])),
            destination_label: None,
            fee_rate_sats_per_vb: 1,
            coins: 2,
            total_in_sats: 2,
            total_fee_sats: 1,
            rounds: vec![
                ConsolidationRound {
                    txs: 1,
                    inputs: 2,
                    fee_sats: 1,
                };
                rounds
            ],
            result_coins: 1,
            skipped_uneconomic: 9,
            skipped_unconfirmed: unconfirmed,
            left_for_next_run: left,
            remaining_under_threshold: under,
            empty: None,
        };
        assert!(plan(2, 0, 0, 0).run_again_after(), "later rounds");
        assert!(plan(3, 0, 1, 0).run_again_after(), "later rounds");
        assert!(plan(1, 2, 0, 0).run_again_after(), "two unconfirmed coins");
        assert!(
            plan(1, 1, 1, 0).run_again_after(),
            "one unconfirmed coin and this run's output under the threshold"
        );
        assert!(
            !plan(1, 1, 0, 0).run_again_after(),
            "a lone unconfirmed coin"
        );
        assert!(
            !plan(1, 1, 0, 50).run_again_after(),
            "a lone unconfirmed coin; the coins past the cap need no wait"
        );
        assert!(!plan(1, 0, 1, 0).run_again_after(), "nothing unconfirmed");
        assert!(
            !plan(1, 0, 0, 50).run_again_after(),
            "only the coins past the cap"
        );
    }

    #[test]
    fn draft_and_settings_shapes() {
        let d = Draft {
            id: DraftId(1),
            inputs: vec![],
            outputs: vec![],
            miner_fee_sats: 10_000,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: vec!["dust output".into()],
            change_index: None,
            asset_change_index: None,
        };
        assert_eq!(d.id, DraftId(1));
        let s = Settings {
            fee_rate_sats_per_vb: Some(5),
            paranoid: false,
            services: ServicesSettings::default(),
        };
        assert_eq!(s.fee_rate_sats_per_vb, Some(5));
    }

    /// P6-X135: the pre-import source check — the same parsers the import
    /// runs, nothing else. Throwaway keys generated here are test data.
    #[test]
    fn import_source_reads_judges_wif_and_xpub() {
        let params = Params::REGTEST;
        // A valid regtest WIF (throwaway key, generated in the test).
        let key = [7u8; 32];
        let wif = rl_primitives::address::wif_encode(&key, true, &params);
        assert!(import_source_reads(
            &RestoreSource::Wif(wif.clone()),
            Chain::Regtest
        ));
        // Truncated: the checksum no longer holds.
        assert!(!import_source_reads(
            &RestoreSource::Wif(wif[..wif.len() - 1].to_string()),
            Chain::Regtest
        ));
        // One letter changed: base58Check catches it.
        let mut chars: Vec<char> = wif.chars().collect();
        let last = *chars.last().expect("a WIF has a last letter");
        let n = chars.len();
        chars[n - 1] = if last == 'a' { 'b' } else { 'a' };
        let flipped: String = chars.into_iter().collect();
        assert!(!import_source_reads(
            &RestoreSource::Wif(flipped),
            Chain::Regtest
        ));
        // Empty: not a key.
        assert!(!import_source_reads(
            &RestoreSource::Wif(String::new()),
            Chain::Regtest
        ));
        // An address is not a key: neither parser reads it.
        let addr =
            Address::p2pkh(rl_primitives::hash::Hash160::from_stored([0x42; 20])).display(&params);
        assert!(!import_source_reads(
            &RestoreSource::Wif(addr.clone()),
            Chain::Regtest
        ));
        assert!(!import_source_reads(
            &RestoreSource::Xpub(addr),
            Chain::Regtest
        ));
        // An account xpub from a throwaway mnemonic reads on its own chain…
        let mn = Mnemonic::generate_core_default().expect("test mnemonic");
        let kc = Keychain::from_mnemonic(&mn, "", &params).expect("test keychain");
        let xpub = kc.xpub_for_account(0).expect("account xpub").to_string();
        assert!(import_source_reads(
            &RestoreSource::Xpub(xpub.clone()),
            Chain::Regtest
        ));
        // …and is refused on the other one (the network check is the
        // parser's own).
        assert!(!import_source_reads(
            &RestoreSource::Xpub(xpub),
            Chain::Mainnet
        ));
        // A dump file path carries no parse to judge; words are judged by
        // check_words.
        assert!(import_source_reads(
            &RestoreSource::DumpFile(PathBuf::from("/nonexistent/dump.txt")),
            Chain::Regtest
        ));
        assert!(import_source_reads(
            &RestoreSource::Mnemonic {
                words: "abandon ".repeat(12).trim().to_string(),
                passphrase: None
            },
            Chain::Regtest
        ));
    }
}
