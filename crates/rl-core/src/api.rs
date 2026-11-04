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
use rl_primitives::network::Chain;
use rl_primitives::tx::{AssetMeta, AssetTransfer, Txid};
use zeroize::Zeroizing;

/// A secret value crossing the API (passwords, passphrases).
///
/// PLAN §4.7 spells this type `SecretString`; the dependency pinned by the
/// plan (`zeroize 1.9`) has no such type (it lives in the separate
/// `zeroize_string` crate, which this card does not add). `Zeroizing<String>`
/// provides the same guarantees PLAN line 651 requires — `Debug` prints
/// `Zeroizing(..)` never the contents, and the buffer is wiped on drop — so
/// the alias keeps the frozen signatures verbatim.
pub type SecretString = Zeroizing<String>;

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
    /// Optional SOCKS5 proxy URL (`socks5://host:port`) — P2P, Electrum and
    /// services traffic all honour it (PLAN §5.3).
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
    /// The wallet's coins cannot cover the request.
    InsufficientFunds {
        /// Amount the spend needs, in satoshi.
        required_sats: u64,
        /// Spendable amount available, in satoshi.
        available_sats: u64,
    },
    /// The node rejected a broadcast (fee, policy, finality).
    BroadcastRejected(String),
    /// A draft id that does not exist (expired or never built).
    UnknownDraft,
    /// The asset's `referenceHash` is not a CID (PLAN §6.10; P4-B4-2).
    NotACid(String),
    /// A service fetch failed (the string is a user-safe description;
    /// PLAN §6.10; P4-B4-2).
    Service(String),
    /// I/O failure (data dir, DB, network).
    Io(String),
    /// Anything else (the string is a user-safe description).
    Other(String),
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::NotStarted => write!(f, "core runtime is not started"),
            CoreError::NoWallet => write!(f, "no wallet"),
            CoreError::WalletNotFound(name) => write!(f, "wallet {name:?} not found"),
            CoreError::WalletLocked => write!(f, "wallet is locked"),
            CoreError::WrongPassword => write!(f, "wrong password"),
            CoreError::InsufficientFunds {
                required_sats,
                available_sats,
            } => write!(
                f,
                "insufficient funds: need {required_sats}, have {available_sats}"
            ),
            CoreError::BroadcastRejected(msg) => write!(f, "broadcast rejected: {msg}"),
            CoreError::UnknownDraft => write!(f, "unknown draft id"),
            CoreError::NotACid(cid) => write!(f, "not a CID: {cid}"),
            CoreError::Service(msg) => write!(f, "service error: {msg}"),
            CoreError::Io(msg) => write!(f, "I/O error: {msg}"),
            CoreError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CoreError {}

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

/// RTM balances (satoshi).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balances {
    /// Spent-safe: confirmed (or ChainLocked/IS-locked, per §6.3 semantics).
    pub confirmed_sats: u64,
    /// Seen but not final.
    pub unconfirmed_sats: u64,
    /// Reserved in futures/locks.
    pub future_locked_sats: u64,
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
    /// Distinct /16 subnets represented (diversity, §5.3).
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

/// Source of [`Core::restore_wallet`] (spec 13: words|xpub|dumpwallet|wif).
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
}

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
    /// Restore warning lines (dumpwallet source only): the accounts Core
    /// reported missing ("Core reported account N missing") and the P2SH
    /// script lines this wallet version cannot restore ("N P2SH scripts
    /// not restored (v0 has no P2SH)"). Empty on create and on the
    /// mnemonic / xpub / WIF restore sources.
    ///
    /// Contract change (card P3-H10, decision 2, verified): B3's
    /// `ImportResult.warnings` reaches the CLI result through this field
    /// (same pattern as the P3-B4-1 TxStatus contract change).
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// query values

/// Filter for [`Core::history`].
#[derive(Clone, Debug, Default)]
pub struct HistoryQuery {
    /// Inclusive start timestamp (Unix seconds).
    pub from: Option<i64>,
    /// Inclusive end timestamp (Unix seconds).
    pub to: Option<i64>,
    /// Only labelled entries.
    pub label: Option<String>,
    /// Only one asset (base RTM = `None`).
    pub asset_id: Option<String>,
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
    /// Asset transfer data (outputs that carry it; spec 06).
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
    /// Special fee (futures/assets, whole RTM → satoshi), if any.
    pub special_fee_sats: Option<u64>,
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
    /// Whether either trigger has fired at current tip.
    pub spendable: bool,
}

// ---------------------------------------------------------------------------
// spending values (build → review → confirm)

/// Fee/trigger parameters for an optional future in a send (§6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FutureParams {
    /// Block-count maturity trigger (`None` disables).
    pub maturity: Option<i32>,
    /// Seconds lock-time trigger (`None` disables).
    pub lock_time: Option<i32>,
    /// Allow the destination to update the future.
    pub updatable_by_destination: bool,
}

/// Request for [`Core::draft_send`] (RTM, optional future wrapper).
#[derive(Clone, Debug)]
pub struct SendRequest {
    /// Destination address.
    pub to: Address,
    /// Amount in satoshi.
    pub amount_sats: u64,
    /// Label to attach to the destination.
    pub label: Option<String>,
    /// Custom fee rate (satoshi/vB); `None` = wallet default.
    pub fee_rate_sats_per_vb: Option<u32>,
    /// Wrap the payment in a future when set.
    pub future: Option<FutureParams>,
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
}

/// Opaque handle to a [`Draft`] awaiting confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DraftId(pub u64);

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
    },
    /// A wallet tx appeared or changed state.
    TxChanged(TxSummary),
    /// Balances moved.
    BalanceChanged(Balances),
    /// Peer count/state changed.
    PeersChanged(PeerSummary),
    /// A warning the UI should surface.
    Warning(CoreWarning),
}

// ---------------------------------------------------------------------------
// Core

/// The wallet runtime (PLAN §4.7). Owns the tokio runtime and every service;
/// CLI/GUI hold at most one instance.
pub struct Core {
    /// SOCKS5 proxy from [`CoreConfig`] — service traffic honours it
    /// (PLAN §5.3; P4-B4-2).
    socks5: Option<String>,
    /// Non-default service endpoints — a `#[cfg(test)]` seam pointing the
    /// mock server tests at a local listener; production is always `None`.
    #[cfg(test)]
    endpoints: Option<rl_services::Endpoints>,
    /// The lazily-built outbound service client (PLAN §6.10; P4-B4-2):
    /// built on first use with the wallet's persisted settings, rebuilt
    /// only when they change (the 5-min / 24 h caches live in it).
    services: std::sync::Mutex<Option<rl_services::ServiceClient>>,
    /* runtime, services — internal; frozen surface only */
    _private: (),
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
            #[cfg(test)]
            endpoints: None,
            services: std::sync::Mutex::new(None),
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
            services: std::sync::Mutex::new(None),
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

    /// Create a wallet; returns the words exactly once (PLAN §4.7).
    pub async fn create_wallet(&self, _req: CreateWallet) -> Result<WalletInfo, CoreError> {
        crate::core::with_runtime(|rt| rt.create_wallet(&_req))
    }

    /// Restore from words|xpub|dumpwallet|wif (spec 13).
    pub async fn restore_wallet(&self, _req: RestoreWallet) -> Result<WalletInfo, CoreError> {
        crate::core::with_runtime(|rt| rt.restore_wallet(&_req))
    }

    /// Unlock the vault for keychain operations.
    pub async fn unlock(&self, _password: SecretString) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| rt.unlock(_password.as_bytes()))
    }

    /// Lock the vault (drops in-memory key material).
    pub async fn lock(&self) {
        let _ = crate::core::with_runtime(|rt| {
            rt.lock();
            Ok(())
        });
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

    /// Full detail for one tx (`None` if unknown).
    ///
    /// Row 531 (P3-B4-1): fee math from known inputs — `miner_fee_sats` is
    /// `sum(inputs) − sum(outputs)` when every input value is ledger-known.
    /// No wallet reads as "unknown" (`None`); corrupt data fails loudly.
    pub async fn tx_detail(&self, txid: Txid) -> Option<TxDetail> {
        match crate::core::with_runtime(|rt| crate::queries::tx_detail(rt, txid)) {
            Ok(d) => d,
            Err(CoreError::NoWallet) => None,
            Err(e) => panic!("tx_detail failed (ledger data): {e}"),
        }
    }

    /// Asset balances (spec 06).
    ///
    /// Row 536 (P4-B2-1): one [`AssetBalance`] per held asset — the
    /// ledger's unspent, live asset coins aggregated. `balance` sums base
    /// units; for unique assets each coin contributes the range
    /// `[unique_id, unique_id + amount/COIN)` and adjacent or overlapping
    /// ranges merge (`unique_ids` is the merged ranges as flat
    /// `[start, end, …]` pairs, end exclusive). `meta` stays `None` until
    /// P4-A3 resolves asset metadata.
    pub async fn assets(&self) -> Vec<AssetBalance> {
        match crate::core::with_runtime(|rt| crate::queries::assets(rt)) {
            Ok(list) => list,
            Err(CoreError::NoWallet) => Vec::new(),
            Err(e) => panic!("assets failed (ledger data): {e}"),
        }
    }

    /// Future locks with countdown state (§6.7).
    ///
    /// Row 541 (P3-B4-1): v0 lists the ledger's unspent
    /// `FLAG_FUTURE_LOCKED` coins — triggers decode from each coin's
    /// creating future tx, `spendable` mirrors the ledger's
    /// `validateFutureCoin` rule (either trigger fires, §3.5).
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

    // spending: build → review → confirm

    /// Build an RTM spend (optionally wrapped in a future).
    ///
    /// Row 553 (P3-B3-2): B2's selection + B3-1's builder; the fee rate is
    /// the request's, else the wallet setting, else the NORMAL preset.
    /// A future wrapper is a P4 surface: refused with a typed error.
    pub async fn draft_send(&self, req: SendRequest) -> Result<Draft, CoreError> {
        crate::core::with_runtime(|rt| crate::send::draft_send(rt, &req))
    }

    /// Build an asset spend (spec 06).
    ///
    /// Row 558 (P3-B3-2): asset sends arrive in P4 — a typed refusal,
    /// never `unimplemented!`.
    pub async fn draft_asset_send(&self, _req: AssetSendRequest) -> Result<Draft, CoreError> {
        Err(CoreError::Other("asset sends arrive in P4".into()))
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
    pub async fn confirm(&self, draft: DraftId, password: SecretString) -> Result<Txid, CoreError> {
        let pw = password.to_string().into_bytes();
        let (tx, b) = crate::core::with_runtime(|rt| {
            // Unlock first: a wrong password fails with the frozen
            // `WrongPassword` before any other check.
            rt.unlock(&pw)?;
            // Draft lookup before the broadcaster check (P3-G-F2): an
            // unknown draft keeps its `UnknownDraft` error even on an
            // unwired core. Same in-memory predicate `prepare_confirm`
            // applies (`rt.drafts` is the per-session draft map).
            if !rt.drafts.contains_key(&draft) {
                return Err(CoreError::UnknownDraft);
            }
            // Broadcaster before signing (P3-G-F2): fail closed on the
            // missing broadcaster instead of consuming the draft.
            let b = crate::send::broadcaster_of(rt).ok_or_else(|| {
                CoreError::Other(
                    "no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)"
                        .into(),
                )
            })?;
            let tx = crate::send::prepare_confirm(rt, draft, &pw)?;
            Ok((tx, b))
        })?;
        b.broadcast(&tx).await
    }

    // settings

    /// Persist wallet settings.
    ///
    /// Row 574 (P3-B4-1): the fee rate lands on the shared
    /// `settings/fee_rate` key `draft_send` reads (`None` clears it, so the
    /// NORMAL preset applies again); `paranoid` on `settings/paranoid`.
    pub async fn set_settings(&self, s: Settings) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| crate::queries::set_settings(rt, &s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
    use rl_wallet::ledger::{Ledger, LedgerEvent};
    use std::path::{Path, PathBuf};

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

        #[tokio::test]
        async fn confirm_without_broadcaster_saves_nothing() {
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
                password: SecretString::new("pw".to_string()),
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
                    amount_sats: 1_000_000,
                    label: None,
                    fee_rate_sats_per_vb: None,
                    future: None,
                })
                .await
                .unwrap_or_else(|e| panic!("draft_send: {e}"));

            // No broadcaster wired: the typed error names --connect...
            let e = core
                .confirm(draft.id, SecretString::new("pw".to_string()))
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
                .confirm(draft.id, SecretString::new("pw".to_string()))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
                "draft should have survived the failed confirm: {e:?}"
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
            },
            sync: SyncProgress {
                phase: SyncPhase::Headers,
                height: 100,
                target_height: 200,
                peers: 8,
                eta_secs: Some(60),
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
            }),
            Event::Tip {
                height: 7,
                hash: BlockHash::ZERO,
                chainlocked: false,
            },
            Event::TxChanged(TxSummary {
                txid: Txid::ZERO,
                height: None,
                timestamp: 0,
                status: TxStatus::Unconfirmed,
                net_sats: 0,
                label: None,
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
        };
        assert_eq!(d.id, DraftId(1));
        let s = Settings {
            fee_rate_sats_per_vb: Some(5),
            paranoid: false,
            services: ServicesSettings::default(),
        };
        assert_eq!(s.fee_rate_sats_per_vb, Some(5));
    }
}
