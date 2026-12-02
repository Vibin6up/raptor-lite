//! SPV runtime wiring (P3-B4-2, PLAN §5.2).
//!
//! One SPV runtime inside [`crate::api::Core`] runs the startup sequence:
//! 1. header sync (P2 `rl_spv::sync`),
//! 2. SML to `tip − 8` (A1 `rl_spv::sml`),
//! 3. sporks (A3 `rl_spv::sporks`),
//! 4. best ChainLock + live mode (A2 `rl_spv::chainlock`),
//! 5. filters + a scan from the wallet's scanned height or checkpoint (A4 `rl_spv::scan`),
//! 6. mempool + isdlock (A5 `rl_spv::mempool`),
//! 7. steady state (`pump`).
//!
//! The SPV side sits behind [`SpvSide`] and the wallet side behind
//! [`WalletWatch`] (the B3-2 [`crate::broadcast::Broadcaster`] pattern:
//! the caller supplies the implementation after `start`, tests supply
//! in-memory fakes). This module maps SPV results into B1's
//! [`LedgerEvent`]s (one SPV fact → one ledger event, each applied inside
//! its own SQLite transaction), owns the [`WatchSet`] lifecycle (the
//! wallet's gap window + unspent outpoints; it grows with them) and the
//! own-tx rebroadcast registry (PLAN §5.9: the steady round rebroadcasts
//! on a timer — the first round after start, then every
//! [`REBROADCAST_SECS`] — until mined, drop 48 h after last sighting).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_electrum::{CheckpointAnchor, ElectrumClient, Endpoint, ProxyAddr, VerifiedHistory};
use rl_primitives::block::{Block, BlockHeader, verify_full_block};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::{Chain, Params};
use rl_primitives::script::Script;
use rl_primitives::tx::{OutPoint, RawTx, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tokio::sync::broadcast;

use crate::api::{CoreError, CoreWarning, Event, PeerSummary, SyncPhase, SyncProgress};
use crate::asset_meta::MetaSource;
use crate::broadcast::Broadcaster;
use crate::events::EventBus;
use crate::hidden_heights::HiddenList;
use crate::queries::map_balances;
use crate::wallet_runtime::{CoreRuntime, IMPORTED_ACCOUNT};

/// PLAN §5.9: an own tx that went unseen for 48 h is dropped
/// (`Dropped`, terminal — only a reorg can resurrect it).
pub const OWN_DROP_SECS: u64 = 48 * 60 * 60;

/// P6-X80: the wallet setting that holds back the unconfirmed own sends an
/// OLD backup brought back. A restore writes `ask <T>` when the backup
/// holds own sends made at or before `T` (the restore's time minus
/// [`OWN_DROP_SECS`]); the steady rebroadcast does not send such a send
/// (one whose record is that old) until the user answers, and while `ask`
/// waits the 48 h drop keeps it too (X80 review C1: its coins stay
/// reserved, so the question is still there to answer). "Send again"
/// clears the setting; "Don't send" writes `keep <T>`, so the hold
/// outlives a restart and the drop settles the sends. Absent or empty: no
/// hold.
pub(crate) const OLD_SENDS_HOLD_KEY: &str = "old_sends_hold";

/// P6-X80: what [`OLD_SENDS_HOLD_KEY`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendsHold {
    /// No hold: every own send is re-sent as before.
    None,
    /// Own sends recorded at or before this time (unix seconds) are not
    /// re-sent; `asking` while the user has not answered yet.
    Before { at: u64, asking: bool },
    /// The setting could not be read or parsed: nothing is re-sent (a
    /// re-send could pay twice, so the hold fails closed).
    All,
}

/// P6-X80: parse [`OLD_SENDS_HOLD_KEY`]'s value (`None` = no row).
pub(crate) fn parse_sends_hold(value: Option<&str>) -> SendsHold {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return SendsHold::None;
    };
    let (state, at) = v.split_once(' ').unwrap_or((v, ""));
    match (state, at.trim().parse::<u64>()) {
        ("ask", Ok(at)) => SendsHold::Before { at, asking: true },
        ("keep", Ok(at)) => SendsHold::Before { at, asking: false },
        _ => SendsHold::All,
    }
}

/// P6-X80: the hold the wallet db `db` carries (fails closed on a read
/// error). No wallet: no hold.
pub(crate) fn read_sends_hold(db: Option<&WalletDb>) -> SendsHold {
    match db.map(|d| d.settings_get(OLD_SENDS_HOLD_KEY)) {
        None => SendsHold::None,
        Some(Ok(v)) => parse_sends_hold(v.as_deref()),
        Some(Err(_)) => SendsHold::All,
    }
}

/// P5-FX-011 (the owner's D8): the steady-round rebroadcast period (10
/// minutes) — the first steady round after start always rebroadcasts,
/// then every own tx that is still unmined is re-sent this often (it
/// replaces the never-run "on new peer" seam of Fable 011, removed by
/// P6-W13).
pub const REBROADCAST_SECS: u64 = 10 * 60;

/// P6-W13: the startup phases' `PeersChanged` throttle — at most one
/// emission per second. The scan's per-batch calls can outpace a real
/// peer change; the counter itself refreshes on every call, only the
/// event is throttled.
pub const PEERS_CHANGED_THROTTLE: Duration = Duration::from_secs(1);

/// P4F-5 decision 1: the sync-side asset resolver retries a failed asset
/// at most every 10 minutes.
pub const ASSET_RESOLVE_RETRY_SECS: u64 = 10 * 60;

/// P4-B1-F5 decision 2: the 48 h relay window in blocks (48 h ÷ 2 min
/// = 1440). At session start a hidden tx may have been mined at most
/// `tip − 1440` blocks ago — older than that, no peer would still relay
/// it, so no full-block fetch can find it (a wallet with a birthday uses
/// the max of the two floors).
const OWN_HIDDEN_WINDOW_BLOCKS: u64 = 1_440;

/// P4-B1-R6 finding 1: how far before an own hidden tx's stored
/// `first_seen` its range starts (15 min). `first_seen` is a wall second on
/// the wallet host, and block stamps are the miners' clocks: a host a few
/// minutes ahead of the miners, or an MTP-legal stale stamp (Core enforces
/// only `nTime > MTP(prev)`, about 5 blocks), puts blocks mined AFTER the
/// first sight at or below `first_seen`. Resolving `first_seen` itself would
/// then start the range past the tx's block, and a restarted session would
/// never find it. Starting a few blocks early costs a few fetches.
const FIRST_SIGHT_MARGIN_SECS: u64 = 15 * 60;

/// P4-B1-F6 decision 1: the full-block catch-up window — 360 blocks
/// (twelve hours of 2-minute blocks). A wallet that was offline while a
/// future or asset mint paid it never sees the payment: no filtered block
/// carries a v3 tx of types 6-10. When this session's catch-up gap
/// `(scanned_height, tip]` fits in the window, its tail is fetched in
/// full; a longer gap warns that the older remainder stays unchecked
/// until a fast restore (Electrum) covers it.
///
/// P4-B1-F6E measured the 720-block window on mainnet at ONE block per
/// connection (`full_block_probe`, 1465320..=1466039): 0.7 MiB of block
/// data — the bytes were never the cost — but 719 s of wall time,
/// dominated by the fresh connect + version handshake per block
/// (~1 s/block); it halved the window to 360 per the card's
/// "over 50 MB or over 5 min" rule. P4-B1-F8 measured it batched 16 per
/// connection (`full_block_probe --batch 16`, 1465775..=1466494,
/// 2026-11-05): 0.7 MiB in 25.9 s — 45 connections instead of 720, ~28x
/// faster — so the window comes back to 720 (a day of 10-minute blocks).
///
/// P6-X123: mainnet has no window (see [`HiddenList`]); every other chain
/// keeps this one.
const CATCHUP_FULL_BLOCKS: u64 = 720;

/// P6-X123: the full-block catch-up's slice, in blocks: what one fetch holds
/// in memory, and what a pass that is cut loses at most. The first slice
/// takes every listed height, however many ([`HiddenCatchupPlan::first`]).
const HIDDEN_SLICE: usize = 4_000;

/// P6-X123: a closing app ends the full-block fetch within this time.
const HIDDEN_STOP_POLL: Duration = Duration::from_millis(250);

/// P6-X123: a plan this small (a new block or two) shows no step line.
const HIDDEN_QUIET_PLAN: usize = 2;

/// P6-X123: the wallet db's setting beside `catchup_unchecked_from`
/// ([`SpvRuntime::hidden_through`], mainnet).
const HIDDEN_THROUGH_KEY: &str = "hidden_through";

/// P3-B4-7 item 4: the scan's gap-growth loop rescans from the same start
/// while the wallet's watch set grows (a delivered payment to a new own
/// address extends the window). Bounded — a wallet whose window grows on
/// every pass is a bug, not a wallet.
const SCAN_GROWTH_MAX_PASSES: u64 = 8;

/// P6-F015 (Fable 015): how far past the lowest unresolved withheld
/// height the scan's frontier must be before the list resolves against
/// its full blocks MID-PASS. The resume cap is computed per batch, so
/// one bloom false positive (~1 per 860 blocks on mainnet) otherwise
/// pins the persisted resume point at its height − 1 until the pass
/// ends — an interrupted restore then starts over from the pin (11-18:
/// 232,000 → 180,003). A few thousand blocks is the re-ask cost a
/// restart pays when an entry keeps its cap (a genuine payment or an
/// unserved height); each resolve fetches at most one block per
/// withheld height, the same total the pass-end resolve paid.
const RESOLVE_GAP_BLOCKS: u64 = 4_000;

/// P6-X108: how far above the stored marker the ledger's highest mined
/// row must sit before an open without the saved first-scan flag writes
/// it. An earlier scan booked rows far past the marker — the marker was
/// set back (an rc.1 restore/import whose scan stopped mid-range). At
/// most this much above (a withheld payment holding a few blocks down)
/// the wallet stays what it is.
const FIRST_SCAN_ROW_GAP: u64 = 2_000;

/// P4F-6 (finding 012): the fast-restore per-reply read timeout. The
/// ElectrumX server is one hop away and every fast-restore request is
/// small, so a reply that does not arrive within 20 s is treated as
/// lost (the exchange falls back to the P2P scan). The crate default of
/// 120 s is the gen_checkpoints bound and is never used on this path.
const ELECTRUM_FAST_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// The pacer key of the steady finality retry (P5-FX-017c-F1): the
/// outage backs off on the driver's shared pacer under this phase key,
/// alongside the startup's `headers`/`scanning` keys.
const FINALITY_PACER_KEY: &str = "finality";

/// P4F-6 (finding 012): one overall deadline for the whole Electrum
/// exchange — the tip check plus every history burst of every server
/// tried must finish within 60 s (twice PLAN §2.3's 30 s target for the
/// step), plus what the proofs earn. A slow or trickling server then
/// loses: the scan phase falls back to the P2P scan with a warning naming
/// the cause, instead of the restore hanging out the per-reply timeout
/// per request.
///
/// P6-X113: this is the BASE. Every reply of the proof burst moves the
/// deadline on ([`rl_electrum::PROOF_REPLY_CREDIT`], 20 ms): 60 s flat cut
/// every key with more than about 3,200 payments (measured 11-29: 3,815
/// payments = 10,872 replies in 70.8 s, about 155 replies/s). A server
/// slower than 50 replies/s is still cut. Connects, the tip check and the
/// history bursts earn nothing.
const ELECTRUM_EXCHANGE_DEADLINE: Duration = Duration::from_secs(60);

/// P6-X63b (the owner, 11-27, the GUI's quick fallback): the time ALL the
/// configured servers together get to connect and finish the TLS
/// handshake before the fast path gives up on Electrum and the P2P scan
/// runs — no error screen, no question. The transport's own 15 s connect
/// and 15 s handshake bounds apply per server, so two silent servers
/// used to hold a restore up to a minute before the fallback; this caps
/// the wait at about 10 s in total. Until a server connects, each attempt
/// gets a fair share of what is left (split over it and the untried
/// servers after it), so a silent first server cannot spend the whole
/// budget and leave the next one untried: the fallback is for NONE of
/// them connecting. Once a server has connected, a failure mid-exchange
/// keeps the exchange deadline above (today's rule).
pub const ELECTRUM_CONNECT_BUDGET: Duration = Duration::from_secs(10);

/// P6-X63b: the start of the message an Electrum fast restore that
/// reached no server carries (`CoreWarning::ElectrumDisagreement`), so a
/// display can tell "no server answered, the P2P scan runs instead"
/// apart from a disagreement mid-exchange.
pub const ELECTRUM_UNREACHABLE: &str = "no reachable electrum server";

/// P6-X113: the start of the message a fast restore that failed for TIME
/// carries (the exchange deadline or a reply's read timeout), so a display
/// can say it in plain words; see [`ELECTRUM_UNREACHABLE`].
pub const ELECTRUM_TOO_SLOW: &str = "the electrum servers were too slow";

/// P6-X121: the same for one address with more history than a server (or our
/// per-address cap, [`rl_electrum::MAX_HISTORY_PER_ADDRESS`]) takes.
pub const HISTORY_TOO_LARGE: &str = "the history is too long";

/// P6-X121: the same for an exchange that broke off mid-way. With
/// [`ELECTRUM_CROSS_CHECK_DISAGREED`] right after it, the two servers
/// contradicted each other instead.
pub const ELECTRUM_EXCHANGE_FAILED: &str = "electrum exchange failed";

/// P6-X121: see [`ELECTRUM_EXCHANGE_FAILED`].
pub const ELECTRUM_CROSS_CHECK_DISAGREED: &str = "electrum completeness cross-check disagreed";

/// P4F-7 (finding 010, layer 1): the per-reply read timeout of the
/// completeness cross-check's subscribe burst to the other server —
/// the same small-reply shape as the exchange, so the same 20 s bound.
/// The cross-check runs on the exchange's overall deadline; this
/// bounds a reply that never comes on an otherwise live connection.
/// P6-X113: it is also the least time each side of the check gets after
/// the exchange, however late that one ended (a check cut at once would
/// keep every long restore unchecked).
const ELECTRUM_CROSS_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// The completeness cross-check's outcome (P4F-7, finding 010, layer
/// 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrossCheck {
    /// At least one other server agreed on every queried scripthash's
    /// status.
    Agree,
    /// No other server was reachable (or none configured): the restore
    /// is kept, with a "completeness not cross-checked" warning.
    NotChecked,
}

/// Fable F18 (P4-A4-2): how many hashes of the stored tip's ancestry the
/// runtime keeps to place a new tip by ancestry. A `Tip` on a longer
/// replacement branch is a reorg at the meeting point with the stored
/// tip's ancestry — but the side's fork follow truncates the old chain
/// out of the header store first, so the meeting point is only
/// recoverable from the hashes the runtime snapshotted when the stored
/// tip was last applied. 1024 blocks covers every realistic reorg depth
/// precisely; a fork below the window floor falls back to the store's
/// base record (the shared checkpoint anchor) — an over-rollback, never
/// an under-rollback.
const TIP_ANCESTRY_WINDOW: u64 = 1_024;

// ---------------------------------------------------------------------------
// errors + seams

/// Errors from the SPV side or the wallet watch source. Typed end-to-end
/// (AGENTS rule 5); hand-rolled — `thiserror` is not in rl-core's allowlist.
#[derive(Clone, Debug)]
pub enum SpvError {
    /// A startup phase failed; `phase` names which one.
    Phase {
        phase: &'static str,
        message: String,
    },
    /// The wallet watch source failed (derivation or store).
    Watch(String),
}

impl std::fmt::Display for SpvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Phase { phase, message } => write!(f, "spv phase `{phase}` failed: {message}"),
            Self::Watch(m) => write!(f, "wallet watch: {m}"),
        }
    }
}

impl std::error::Error for SpvError {}

/// P4-B1-F5 decision 3: why one endpoint failed to serve a full block.
/// The catch-up pass retries the height on another endpoint — and logs
/// ONLY the endpoint and the reason (rule 8: never a tx or key).
#[derive(Clone, Debug)]
pub struct HiddenFetchError {
    /// The endpoint that failed (`host:port`).
    pub endpoint: String,
    /// The transport/decode failure, human-readable.
    pub reason: String,
}

impl std::fmt::Display for HiddenFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "full-block fetch from {}: {}",
            self.endpoint, self.reason
        )
    }
}

impl std::error::Error for HiddenFetchError {}

/// P4-B1-F8: the future returned by a batch fetch — one element per
/// requested hash (in input order). Named so the trait + impls stay
/// under clippy's `type_complexity` threshold.
pub type HiddenBatchFetch<'a> =
    Pin<Box<dyn Future<Output = Vec<Result<Block, HiddenFetchError>>> + Send + 'a>>;

/// P4-B1-F5 decision 3: a full-block provider for the hidden-tx
/// confirmation pass. Production is the TCP fetcher in [`crate::live`]
/// (one `rl_spv::sync::TcpSegmentFetcher` over the wired endpoints); unit
/// tests supply a fake. `fetch` must not panic; a `Err` only means this
/// endpoint could not serve `hash` (the height stays unfetched for retry).
pub trait HiddenBlockFetcher: Send + Sync {
    /// Fetch the full block `hash`.
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>>;

    /// P4-B1-F8 decision 3: fetch a batch of full blocks. The default
    /// implementation loops `fetch` one by one (checking `deadline`
    /// before each element), so a provider (or a test fake) that
    /// implements only `fetch` keeps working unchanged. Production
    /// (`TcpHiddenFetcher`, [`crate::live`]) overrides it: P6-F014b —
    /// all wired peers fetch CONCURRENTLY (the chunks of 16 spread
    /// across them, one kept-open connection per peer); a hash a peer
    /// failed is retried on another peer inside the fetcher, and once
    /// `deadline` passes the not-yet-served hashes fail while what
    /// arrived is returned. Result order matches `hashes`; an `Err`
    /// means this provider could not serve that hash (the height stays
    /// unfetched for the next pass).
    fn fetch_many<'a>(
        &'a self,
        hashes: &'a [Hash256],
        deadline: Option<Instant>,
    ) -> HiddenBatchFetch<'a> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
                if let Some(d) = deadline
                    && Instant::now() >= d
                {
                    out.push(Err(HiddenFetchError {
                        endpoint: "<deadline>".to_string(),
                        reason: "the sync deadline passed".to_string(),
                    }));
                    continue;
                }
                out.push(self.fetch(*h).await);
            }
            out
        })
    }
}

/// The production fetcher slot: `wire_live_side` (live.rs) writes it next
/// to the SPV side; `ensure_spv` hands each new runtime a clone.
static HIDDEN_FETCHER: OnceLock<Mutex<Option<Arc<dyn HiddenBlockFetcher>>>> = OnceLock::new();

/// Wire the production full-block fetcher (P4-B1-F5 decision 3) — the same
/// seam as [`set_spv_side`].
pub fn set_hidden_fetcher(fetcher: Arc<dyn HiddenBlockFetcher>) {
    *HIDDEN_FETCHER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(fetcher);
}

/// The wired fetcher, if any (a runtime without one keeps its heights
/// unfetched — `tick` protects the txs, nothing aborts).
fn hidden_fetcher_slot() -> Option<Arc<dyn HiddenBlockFetcher>> {
    let slot = HIDDEN_FETCHER.get()?;
    match slot.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// P6-F014b (finding 014 item 5): the SPV side's current long-step
/// label — what the scan line should show while a full-block pass runs
/// ("checking 1,720 withheld transactions", "reading 2,638 blocks for
/// futures and assets") instead of a finished-looking `scanning N/N eta 0s`. The
/// CLI and GUI read it when they build their lines; the passes
/// set/clear it around their fetch. A process-global slot like
/// [`HIDDEN_FETCHER`]: one SPV pass runs at a time (the driver's plain
/// thread / the sync loop), so a plain Mutex is enough.
static SYNC_STEP: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// The current long-step label, if a pass is mid-fetch (P6-F014b), for
/// the progress displays (CLI `sync` line, GUI sync pill).
pub fn spv_sync_step() -> Option<String> {
    let slot = SYNC_STEP.get_or_init(|| Mutex::new(None));
    match slot.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn set_sync_step(step: Option<String>) {
    let slot = SYNC_STEP.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = step;
}

/// P6-X107: the step while a scan looks for its peers.
const PEER_SEARCH_STEP: &str = "looking for fast peers";

/// P6-X107: the step [`PEER_SEARCH_STEP`] stands in for (a re-check of
/// earlier blocks looks for peers too).
static STEP_BEFORE_SEARCH: Mutex<Option<String>> = Mutex::new(None);

/// P6-X107: show [`PEER_SEARCH_STEP`] while a scan looks for its peers (the
/// observer [`crate::live::wire_live_side`] registers).
pub(crate) fn show_peer_search(on: bool) {
    let mut before = STEP_BEFORE_SEARCH.lock().unwrap_or_else(|p| p.into_inner());
    if on {
        *before = spv_sync_step();
        set_sync_step(Some(PEER_SEARCH_STEP.to_owned()));
    } else {
        set_sync_step(before.take());
    }
    drop(before);
    nudge_sync_progress();
}

/// P6-X60: the running header extension's `(fetched, total)` headers, or
/// `None`. A wallet that starts below the header store's base (an older
/// birthday, a key import) waits for the header pass to extend the store
/// down first — minutes on mainnet, while the scan numbers cannot move.
/// rl-spv's slot, read here so the GUI keeps its one dependency; the
/// observer [`crate::live::wire_live_side`] registers re-sends the sync
/// progress on every change.
pub fn spv_header_extension() -> Option<(u64, u64)> {
    rl_spv::live::header_extension_progress()
}

/// P6-X60 (the owner: "we don't want them to get messed up from a secondary
/// scan they don't know is going on"): the growth rescan pass running now
/// (2 and up; 0 = none), for the progress screens' "Pass 2" line. A
/// process-global slot like [`SYNC_STEP`]; a slot of its own because the
/// passes' withheld checks set and clear the step mid-pass.
static SCAN_PASS: AtomicU32 = AtomicU32::new(0);

/// P6-X60: the growth rescan's pass number (2 and up) while one runs.
pub fn spv_scan_pass() -> Option<u32> {
    match SCAN_PASS.load(Ordering::Acquire) {
        0 | 1 => None,
        n => Some(n),
    }
}

/// P6-X63b: what this startup's fast restore (the verified Electrum
/// path) is doing, for the first-scan screens' step list and their
/// "using the peer-to-peer network instead" line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastRestoreStatus {
    /// The exchange with the Electrum servers is running.
    Asking,
    /// The servers' history was proven and kept.
    Done,
    /// No server connected within [`ELECTRUM_CONNECT_BUDGET`] (or every
    /// one refused): the P2P scan runs instead.
    Unreachable,
    /// A server answered but the exchange failed (a disagreement, an
    /// unproven reply, a timeout mid-exchange): the P2P scan runs, with
    /// the `ElectrumDisagreement` warning as before.
    Failed,
}

/// P6-X63b: the fast-restore status slot (0 = no attempt in this
/// startup; 1..=4 = the [`FastRestoreStatus`] variants). Process-global
/// like [`SCAN_PASS`]: one startup runs at a time.
static FAST_RESTORE_STATUS: AtomicU32 = AtomicU32::new(0);

/// P6-X63b: the startup fast restore's status, `None` while this
/// startup has not tried it.
pub fn spv_fast_restore_status() -> Option<FastRestoreStatus> {
    match FAST_RESTORE_STATUS.load(Ordering::Acquire) {
        1 => Some(FastRestoreStatus::Asking),
        2 => Some(FastRestoreStatus::Done),
        3 => Some(FastRestoreStatus::Unreachable),
        4 => Some(FastRestoreStatus::Failed),
        _ => None,
    }
}

fn set_fast_restore_status(status: Option<FastRestoreStatus>) {
    let n = match status {
        None => 0,
        Some(FastRestoreStatus::Asking) => 1,
        Some(FastRestoreStatus::Done) => 2,
        Some(FastRestoreStatus::Unreachable) => 3,
        Some(FastRestoreStatus::Failed) => 4,
    };
    FAST_RESTORE_STATUS.store(n, Ordering::Release);
}

/// P6-X113: how far the running fast restore's proofs are: payments
/// proven (high 32 bits) of the payments the server listed (low 32 bits);
/// 0 while nothing is listed yet. Process-global like
/// [`FAST_RESTORE_STATUS`], one slot so a reader never sees the count of
/// one update with the total of another.
static FAST_RESTORE_PROGRESS: AtomicU64 = AtomicU64::new(0);

/// P6-X113: the fast restore's `(payments proven, payments listed)`,
/// `None` while no server has listed one in this startup. Every further
/// look at a grown address window adds its own payments to both.
pub fn spv_fast_restore_progress() -> Option<(u64, u64)> {
    unpack_progress(FAST_RESTORE_PROGRESS.load(Ordering::Acquire))
}

fn set_fast_restore_progress(done: usize, total: usize) {
    FAST_RESTORE_PROGRESS.store(pack_progress(done, total), Ordering::Release);
}

/// The slot's value; a count above the total is the total. (Both are far
/// below u32 through the history caps, clamped all the same.)
fn pack_progress(done: usize, total: usize) -> u64 {
    let cap = |n: usize| u64::from(u32::try_from(n).unwrap_or(u32::MAX));
    (cap(done.min(total)) << 32) | cap(total)
}

fn unpack_progress(slot: u64) -> Option<(u64, u64)> {
    let (done, total) = (slot >> 32, slot & u64::from(u32::MAX));
    (total > 0).then_some((done, total))
}

/// P6-X113: the proof counter re-emits the sync line at most this often.
const PROGRESS_NUDGE_GAP: Duration = Duration::from_millis(250);

/// P6-X113: whether the proof counter's change at `now` is shown: the
/// first one, then one per [`PROGRESS_NUDGE_GAP`].
fn progress_nudge_due(last: &mut Option<Instant>, now: Instant) -> bool {
    let due = last.is_none_or(|t| now.saturating_duration_since(t) >= PROGRESS_NUDGE_GAP);
    if due {
        *last = Some(now);
    }
    due
}

/// P6-X60: the pass slot for pass index `pass` of a pass loop (0-based),
/// or clear it (`None`).
fn set_scan_pass(pass: Option<u64>) {
    let n = pass.map_or(0, |p| u32::try_from(p + 1).unwrap_or(u32::MAX));
    SCAN_PASS.store(n, Ordering::Release);
}

/// P6-X60: clears the pass slot when a pass loop ends on any path (an
/// error return included).
struct ScanPassClear;

impl Drop for ScanPassClear {
    fn drop(&mut self) {
        set_scan_pass(None);
    }
}

/// P6-F014b: re-emit the cached `SyncProgress` (unchanged) so the UI
/// refreshes mid-pass and picks up the step slot — nothing about the
/// numbers moves. Best-effort: with no runtime in the slot there is
/// nothing to publish to, same as `set_retry_report`.
pub(crate) fn nudge_sync_progress() {
    let _ = crate::core::with_runtime(|rt| {
        let s = rt.events.snapshot().sync;
        rt.events.emit(Event::Sync(s));
        Ok(())
    });
}

// P6-F014b: thousands separators for the step labels ("1,720", per the
// finding's example). P6-V30: the one copy lives in `rl_core::amount`.
use crate::amount::group_digits;

/// P6-V43 (finding 049): what the user reads when a payment stays
/// `Unverified` because only one mempool peer can relay it (two peers: each
/// watched item goes to one of them). It rides the existing
/// `Warning(Message)` event (P6-F002's route; no contract change): the
/// Activity row has no hint slot and `TxSummary` is frozen.
pub const ONE_PEER_HINT: &str = "Unverified payment: seen by one peer; waiting for a block.";

/// P6-X65 (X45-d1 review C2): what the user reads when a wallet that
/// appeared while the app runs (a restore, an import, a backup) cannot be
/// opened for its history: a write-locked or failing wallet db makes every
/// attach round fail. Sent once per failing spell (the next successful
/// attach clears the latch); it rides the existing `Warning(Message)` event
/// (no contract change), and the same text is the snapshot's
/// `SyncProgress.last_error` while the spell lasts.
pub const ATTACH_FAILED_WARNING: &str = "Could not open this wallet's history — retrying. \
                                         Balance and activity may be incomplete until it opens.";

/// P6-X136: the notice a fresh wallet (no watched addresses yet) gets once it
/// reaches the scan pass — with nothing to watch the scan and mempool phases
/// are skipped. The CLI prints it; the GUI shows nothing.
pub const NO_WATCHED_ADDRESSES_WARNING: &str =
    "no watched addresses: scan and mempool phases skipped";

/// Facts the SPV side reports to the runtime. Each maps to exactly one
/// [`LedgerEvent`] (or an API warning / no-op) — see
/// [`SpvRuntime::on_event`].
#[derive(Clone, Debug)]
pub enum SpvEvent {
    /// New tip (initial header-sync result or steady state).
    Tip {
        /// Tip height.
        height: u64,
        /// Tip block hash (wire/internal byte order, AGENTS rule 7).
        hash: Hash256,
        /// Highest contiguous header with verified PoW (PLAN §5.5).
        pow_verified_through: u64,
        /// In-force ChainLock height, if any (≥ it ⇒ `Final`).
        chainlocked_height: Option<u64>,
        /// Whether the pass or round that reported the tip was agreed by
        /// the connected peers (P5-FX-028a-F1; carried through to
        /// [`Event::Tip::agreed`]).
        agreed: bool,
    },
    /// A reorg (PLAN §5.10): everything mined above the fork point rolls
    /// back to `Pending`.
    Reorg {
        /// The fork point (height kept).
        fork_height: u64,
    },
    /// A scan-delivered wallet tx (verified PMT) mined at `height`.
    ScanTx {
        /// The mined tx.
        tx: RawTx,
        /// Mined height.
        height: u64,
        /// The mining block hash.
        block_hash: Hash256,
        /// P6-X162: the tx's id, computed once on the bytes as they
        /// arrived (the wire path hashes the frame payload; the restore
        /// path the stored raw bytes) — equals `tx.txid()`, carried so
        /// matching, booking and the ledger write never re-hash the tx.
        txid: Txid,
    },
    /// Scan defence disagreement (PLAN §5.8 missing-tx defence).
    ScanWarning {
        /// User-safe description (never secrets, AGENTS rule 8).
        message: String,
    },
    /// The scan range completed cleanly.
    ScanDone,
    /// A peer relayed `tx` unconfirmed.
    Seen {
        /// The relayed tx.
        tx: RawTx,
        /// Distinct peers that have delivered it so far (2+ ⇒ `Pending`).
        peers: u32,
        /// P6-X162: the tx's id, computed once on the bytes as they
        /// arrived (the peer's frame payload) — equals `tx.txid()`,
        /// carried so booking and the ledger write never re-hash the tx.
        txid: Txid,
    },
    /// P6-V43 (finding 049): the mempool watcher found that no second relay
    /// can count for `txid`. With exactly two mempool peers each watched
    /// item goes to ONE of them (so no peer sees the whole watch set), and
    /// with more peers every peer sharing the item may sit in the
    /// deliverer's /16. The row stays `Unverified` until a block (or a
    /// verified lock); while it does, the runtime says so once per tx:
    /// [`ONE_PEER_HINT`]. Fed after the round's `Seen`s.
    SeenByOnePeer { txid: Txid },
    /// A verified deterministic lock arrived for `txid`. Honoured only
    /// while the finality chain is up — while it is down (`finality_down`)
    /// an unverifiable lock isn't a lock, and the row keeps its current
    /// status (P5-FX-017b).
    Locked { txid: Txid },
    /// A tracked tx left the mempool: a merkleblock PROVEN against one of
    /// our stored headers matched it (P3-H1).
    Gone {
        /// The mined txid.
        txid: Txid,
        /// The height of the proven block (from our stored header).
        height: u64,
        /// The proven block hash (wire/internal byte order, AGENTS rule 7).
        block_hash: Hash256,
    },
    /// A conflict: `txid` lost to `by` (typically a mined tx).
    Conflict { txid: Txid, by: Txid },
}

/// Result of phase 1 (header sync, P2).
#[derive(Clone, Copy, Debug)]
pub struct HeaderPhase {
    /// The synced tip height.
    pub tip: u64,
    /// The tip block hash (wire/internal byte order).
    pub hash: Hash256,
    /// Highest contiguous header with verified PoW (PLAN §5.5).
    pub pow_verified_through: u64,
    /// P3-B4-10 (PLAN §5.10): the side followed a reorg across a restart
    /// — every connected peer agreed that the stored tip was gone — and
    /// truncated the header store to this fork height before syncing the
    /// peers' chain. `None` when no fork was found (the normal case).
    /// `startup` rolls the ledger back to it (a `Reorg` event BEFORE the
    /// tip arrives) and caps the scan resume point at it.
    pub forked_at: Option<u64>,
    /// Peers that handshaked and announced a tip for this call (P3-H4) —
    /// the count behind [`Self::agreed`].
    pub peers: usize,
    /// Whether the tip is peer-agreed (P3-H4, Fable F16): the §5.13
    /// synced verdict (≥ 3 peers on ≥ 2 distinct /16 networks), or —
    /// regtest only — the no-progress exit a one-/16 loopback cluster
    /// always stops on. On mainnet's no-progress and pass-budget exits
    /// this is `false`, and `startup` must not let such a tip advance
    /// Final by depth: it passes the ledger the `pow_verified_through`
    /// the ledger already holds, warns, and leaves Confirmed rows
    /// Confirmed until an agreed tip carries the frontier past their 6th
    /// confirmation (ChainLock Final is unaffected).
    pub agreed: bool,
}

/// Result of phase 4 (best ChainLock + live mode, A2).
#[derive(Clone, Copy, Debug, Default)]
pub struct ClPhase {
    /// The in-force ChainLock height (the ledger's `chainlocked_height`).
    pub chainlocked_height: Option<u64>,
    /// PLAN §5.7 live mode: the best verified CL is within
    /// `CL_LIVE_WINDOW` of the tip.
    pub live: bool,
}

/// Result of phase 5 (filters + scan, A4).
#[derive(Clone, Debug)]
pub struct ScanPhase {
    /// The last fully-scanned height.
    pub scanned: u64,
    /// Events produced during the scan.
    pub events: Vec<SpvEvent>,
    /// Matched payments no peer delivered even after one re-request
    /// `(txid, height)` (P3-H7, F20) — a non-empty list caps the
    /// persisted resume point below the lowest of them so the next
    /// sync re-asks the payment's range.
    pub withheld: Vec<(Hash256, u64)>,
}

/// One batch of a streaming scan (P4-A6-2): the events of at most
/// [`rl_spv::live::SCAN_BATCH_BLOCKS`] fully-scanned blocks. The
/// runtime applies the batch and persists `scanned_height` = `scanned`,
/// capped below any withheld txid (P3-H7), so an interrupted restore
/// resumes at the next batch instead of the start of the range.
#[derive(Clone, Debug)]
pub struct ScanBatch {
    /// The batch's highest fully-scanned height.
    pub scanned: u64,
    /// Events produced since the previous batch, in delivery order.
    pub events: Vec<SpvEvent>,
    /// Matched payments no peer delivered even after one re-request
    /// `(txid, height)` (P3-H7, F20) whose height this batch covers —
    /// the persisted resume point caps below the lowest of them.
    pub withheld: Vec<(Hash256, u64)>,
    /// The whole range is scanned.
    pub done: bool,
}

/// P6-X19: the settings key of the growth floor — `start - 1` of a scan
/// pass in which a batch grew the gap window. While it is set and below
/// `scanned_height`, the blocks `(floor, scanned_height]` were stored
/// before the growth and have not been re-covered with the grown window.
/// An empty value is "not set".
const GROWTH_FLOOR_KEY: &str = "scan_growth_floor";

/// P6-X69: the settings key of the re-check cursor. While a growth floor
/// stands, the blocks `(floor, cursor]` have been re-checked with the
/// current window and need no second visit: an interrupted re-check goes on
/// at `cursor + 1`. Written with a re-check batch's own rows. Empty (or
/// absent) is "at the floor". The no-miss rules:
/// 1. every growth (a `note_growth_floor` call, also one that keeps the
///    floor's value; a mark that grows the window; any gain the re-check
///    itself sees) empties it: the range is owed again under the wider
///    window;
/// 2. a marker that moves down (a fork rewind, a withheld cap) takes it
///    down too (`min(cursor, marker)`);
/// 3. it is emptied in the same transaction that clears the floor.
const RECHECK_CURSOR_KEY: &str = "scan_recheck_through";

/// P6-X69: where the wallet's scan stands, for the progress screens and
/// the logs (a process-global slot beside [`spv_scan_pass`] and
/// [`spv_sync_step`]; no `SyncProgress` change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanState {
    /// The first scan of the wallet's range is running (or was cut).
    Initial,
    /// The scanned range owes a check with a wider watch (the check for
    /// spent coins after the first scan, or a gap-window growth).
    Recheck,
    /// Everything stored is final; only new blocks are being added.
    CatchUp,
    /// Scanned to the tip, nothing owed.
    Settled,
}

#[cfg(not(test))]
fn scan_state_slot<R>(f: impl FnOnce(&AtomicU32) -> R) -> R {
    static SCAN_STATE: AtomicU32 = AtomicU32::new(0);
    f(&SCAN_STATE)
}

/// In the lib's own tests one per thread (each test runs on its own): the
/// round of a test beside it must not answer for it.
#[cfg(test)]
fn scan_state_slot<R>(f: impl FnOnce(&AtomicU32) -> R) -> R {
    thread_local! {
        static SCAN_STATE: AtomicU32 = const { AtomicU32::new(0) };
    }
    SCAN_STATE.with(f)
}

/// P6-X69: the scan's state, or `None` before any scan phase has run.
pub fn spv_scan_state() -> Option<ScanState> {
    match scan_state_slot(|s| s.load(Ordering::Acquire)) {
        1 => Some(ScanState::Initial),
        2 => Some(ScanState::Recheck),
        3 => Some(ScanState::CatchUp),
        4 => Some(ScanState::Settled),
        _ => None,
    }
}

#[cfg(not(test))]
fn first_scan_slot<R>(f: impl FnOnce(&AtomicBool) -> R) -> R {
    static FIRST_SCAN: AtomicBool = AtomicBool::new(false);
    f(&FIRST_SCAN)
}

/// One per thread in the lib's own tests, as [`scan_state_slot`].
#[cfg(test)]
fn first_scan_slot<R>(f: impl FnOnce(&AtomicBool) -> R) -> R {
    thread_local! {
        static FIRST_SCAN: AtomicBool = const { AtomicBool::new(false) };
    }
    FIRST_SCAN.with(f)
}

/// P6-X153: the open wallet's first scan is not settled, so a send or an
/// asset create is refused (`CoreError::FirstScanPending`): the saved flag
/// those read, from the wallet's open to the scan that settles it. For the
/// screens, which say so before the press; the refusal stays the rule.
pub fn spv_first_scan_pending() -> bool {
    first_scan_slot(|s| s.load(Ordering::Acquire))
}

pub(crate) fn set_first_scan_pending(pending: bool) {
    first_scan_slot(|s| s.store(pending, Ordering::Release));
}

pub(crate) fn set_scan_state(state: ScanState) {
    let n = match state {
        ScanState::Initial => 1,
        ScanState::Recheck => 2,
        ScanState::CatchUp => 3,
        ScanState::Settled => 4,
    };
    scan_state_slot(|s| s.store(n, Ordering::Release));
}

/// The lowest withheld height of a list.
fn lowest_withheld(list: &[(Hash256, u64)]) -> Option<u64> {
    list.iter().map(|(_, h)| *h).min()
}

/// [`GROWTH_FLOOR_KEY`]'s value. Empty is unset; a value that does not
/// parse reads as 0 (re-check everything the marker covers — never skip).
fn parse_growth_floor(value: &str) -> Option<u64> {
    if value.is_empty() {
        None
    } else {
        Some(value.parse::<u64>().unwrap_or(0))
    }
}

/// The lower of two optional heights (either one when only one is set).
fn min_height(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// P6-X19: how a growth re-check ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Recheck {
    /// Nothing is owed (no floor, or the re-check finished and cleared it).
    Done,
    /// The floor stays set: no watch yet, paused mid-pass, or still growing
    /// at the pass cap.
    Held,
    /// P6-X45b (X52a review C2): the floor stays set because the scan is
    /// paused, on ground the header store covers, before the re-check ran.
    /// As `Held`, except that a steady round keeps an "incomplete" state
    /// that stands (`pump_uncovered`): the store may have come to cover
    /// the floor while the user was paused, but nothing was re-checked yet.
    Paused,
    /// The header store does not cover the re-check's first height.
    Uncovered(u64),
    /// P6-X50 (a4 fix-check, GPT F3): the side's scan failed (peers). The
    /// floor stays set and nothing was cleared, as for `Held`; a steady
    /// round still runs its header pass, then returns this error.
    ScanFailed(CoreError),
}

/// One scan batch of a steady-state round (P6-X03, finding 213): the
/// batch's events and the resume point they stand for. The runtime stores
/// both in one database transaction — the marker is never on disk ahead of
/// the batch's transactions.
#[derive(Clone, Debug)]
pub struct PumpScanBatch {
    /// The batch's scan events (ScanTx / ScanWarning / ScanDone), in
    /// delivery order.
    pub events: Vec<SpvEvent>,
    /// `scanned_height` once the events are stored: the batch's highest
    /// fully-scanned height, capped below the lowest withheld payment
    /// (P3-H7).
    pub resume: u64,
    /// P6-X69: the batch's highest fully-scanned height, NOT capped. The
    /// runtime raises the marker to it once every withheld entry of the
    /// round is settled from its verified full block.
    pub scanned: u64,
    /// P6-X69: the matched transactions no peer delivered in this batch,
    /// `(txid, height)`. The runtime resolves them (scan-resolve) after the
    /// round's batches; before, step 2 never did, and one bloom false
    /// positive made every round scan again from its height.
    pub withheld: Vec<(Hash256, u64)>,
}

/// One steady-state round's facts, in apply order (P6-X03): the header
/// step's events, then the scan batches, then the mempool step's events.
#[derive(Clone, Debug, Default)]
pub struct PumpRound {
    /// Step 1: `Reorg` / `Tip`.
    pub head: Vec<SpvEvent>,
    /// Step 2: the scan from `scanned_height + 1`, batch by batch.
    pub scan: Vec<PumpScanBatch>,
    /// Step 3: the mempool step's events.
    pub tail: Vec<SpvEvent>,
    /// P6-X80: the side had no mempool look this round (its mempool step
    /// failed). A wallet attached with reloaded own sends waits for a
    /// round with a look before the 48 h drop runs. `false` (the default)
    /// for a side whose round includes its mempool step.
    pub mempool_skipped: bool,
}

/// Result of phase 6 (mempool + isdlock, A5).
#[derive(Clone, Debug, Default)]
pub struct MempoolPhase {
    /// Events produced by the mempool request.
    pub events: Vec<SpvEvent>,
}

/// The SPV side of the runtime: one method per startup phase, plus the
/// steady-state pump and the watch-set growth hook.
///
/// All methods take `&self` (not `&mut self`) because the runtime holds
/// the side as a shared `Arc<dyn SpvSide>` — the same shape as the
/// existing [`Broadcaster`] seam. A production implementation keeps its
/// own peer/chain state behind interior mutability and drives its tokio
/// runtime internally (PLAN §4.5); the wiring under test stays
/// single-threaded like B1's ledger.
pub trait SpvSide: Send + Sync {
    /// Phase 1: header sync to the best tip (PLAN §5.2 step 3).
    fn headers(&self) -> Result<HeaderPhase, SpvError>;
    /// Phase 2: SML from the last verified block to `tip − 8` (step 4).
    /// Returns the last verified SML block height.
    fn sml(&self, tip: u64) -> Result<u64, SpvError>;
    /// Phase 3: `getsporks`, verify, cache (step 5).
    fn sporks(&self) -> Result<(), SpvError>;
    /// Phase 4: best ChainLock + live mode (step 6).
    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError>;
    /// Phase 5: load filters + scan `[start ..= tip]` (step 7).
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError>;
    /// Phase 5, batched (P4-A6-2): deliver the scan of
    /// `[start ..= tip]` in height batches of at most
    /// [`rl_spv::live::SCAN_BATCH_BLOCKS`] fully-scanned blocks, so the
    /// runtime persists `scanned_height` per batch — an interrupted
    /// restore resumes at the next batch, not the start of the range.
    ///
    /// The default implementation wraps [`Self::scan`] as a single
    /// batch (one call, `done`), so a side without a streaming scanner
    /// keeps working unchanged; the production side overrides it.
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let ph = self.scan(watch, start)?;
        Ok(ScanBatch {
            scanned: ph.scanned,
            events: ph.events,
            withheld: ph.withheld,
            done: true,
        })
    }
    /// Phase 6: `mempool` (+ isdlock verification) (step 8).
    fn mempool(&self) -> Result<MempoolPhase, SpvError>;
    /// Phase 7: one steady-state pump — new tips, txs, locks, isdlocks.
    fn pump(&self) -> Vec<SpvEvent>;
    /// Phase 7 as the runtime drives it (P6-X03, finding 213): the same
    /// round with its scan step split into batches that carry their resume
    /// point, so the runtime stores a batch's transactions and its marker
    /// together. A side must NOT write `scanned_height` itself.
    ///
    /// The default wraps [`Self::pump`]: every event applies one by one and
    /// no marker moves (a side without a batched scan step).
    fn pump_round(&self) -> PumpRound {
        PumpRound {
            head: self.pump(),
            ..PumpRound::default()
        }
    }
    /// The [`WatchSet`] grew (a new used address / new unspent outpoint):
    /// `filteradd` the new elements and cover the extra range (A4).
    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError>;
    /// The peer facts of this side's latest handshake round (P5-FX-011,
    /// Fable 011): the handshaken peer count and the distinct /16
    /// subnets it spans (the diversity metric the UI shows next to the
    /// limit). The runtime composes them into the [`PeerSummary`] it
    /// publishes as `PeersChanged` when they change. Default `(0, 0)`:
    /// a side that tracks no peers (fakes, the sideless shape) reports
    /// none — the runtime then publishes its limit with a zero count
    /// exactly once, instead of the always-zero "0/0" of Fable 011.
    fn peer_facts(&self) -> (u32, u32) {
        (0, 0)
    }

    /// Fable 016 (D3): the lowest height this wallet needs covered
    /// before a scan may start below it — the runtime computes it from
    /// the wallet's `birthday` (the checkpoint at or below B − 1 day),
    /// `scan_from`, or the resume point, and tells the side before each
    /// header pass: the live side extends its header store down to the
    /// newest checkpoint at or below it (P5-FX-016a). Default no-op: a
    /// fake side covers everything.
    fn cover_from(&self, _height: u64) {}
    /// Whether the side's header store covers `height` (Fable 016 D3 —
    /// the scan's refusal check): a scan start below coverage must be
    /// surfaced (`uncovered_below`) and retried, never silently clamped
    /// (the pre-Fable-016 clamp lost coins below the store's base).
    /// Default `true`: a fake side covers everything.
    fn covers(&self, _height: u64) -> bool {
        true
    }
    /// P6-A2k (PLAN §4.6): a scan just completed — give the header space
    /// back: the side prunes its stored headers below the keep floor
    /// (the latest checkpoint − 60, the ChainLock pins, and
    /// `min_wallet_tx`). Best-effort: a failure only defers the prune to
    /// the next completed scan (the prune is staged — a crash mid-prune
    /// leaves a store that opens). Default no-op: a fake side stores
    /// nothing.
    fn prune_after_scan(&self, _min_wallet_tx: Option<u64>) {}
}

/// Wallet side of the runtime: the source of the [`WatchSet`] (PLAN §5.8 —
/// hash160s of every derived pubkey in the gap window + our unspent
/// outpoints). The production implementation reads CoreRuntime's gap
/// policy + xpub/imported keys + the ledger's utxos; tests use fakes.
/// `&self` because the side is a shared token that mutates the process
/// slot, not the receiver.
pub trait WalletWatch: Send + Sync {
    /// Every watched element right now.
    fn watch(&self) -> Result<WatchSet, SpvError>;
    /// An address on `chain` at `index` is known-used: extend the gap
    /// window (spec 13).
    fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError>;
    /// A delivered scan tx paid an own address (`hash`, a P2PKH hash160
    /// from the tx's outputs): mark it used so the gap window grows
    /// (P3-B4-7 item 4 — `ScanTx` itself never does this). Default no-op
    /// for fakes that manage their own window; imported-only wallets have
    /// nothing to grow.
    fn mark_paid(&self, _hash: &Hash160) -> Result<(), SpvError> {
        Ok(())
    }
    /// P6-X19 (X19-R finding 3): [`Self::mark_paid`] for a scan that found
    /// the payee in a range starting at `floor + 1`. When the mark grows the
    /// gap window, the growth floor (`scan_growth_floor`, the lower of
    /// `floor` and a stored one) commits in the SAME transaction as the
    /// grown window, so no process death can leave the window grown on
    /// disk without the floor; a failed mark stores neither. Returns
    /// whether it stored the floor. The default only marks (`false`): the
    /// runtime then stores the floor itself once it sees the wider watch.
    fn mark_paid_floored(&self, hash: &Hash160, _floor: u64) -> Result<bool, SpvError> {
        self.mark_paid(hash).map(|()| false)
    }
    /// P6-A2k (PLAN §4.6): the lowest confirming-block height of a wallet
    /// tx — the header-prune keep floor (those blocks' headers anchor the
    /// ledger rows' merkle proofs). `None`: no confirmed wallet tx (or the
    /// wallet could not be asked) — no such floor.
    fn min_tx_height(&self) -> Option<u64> {
        None
    }
}

// ---------------------------------------------------------------------------
// own-tx registry (PLAN §5.9)

/// A broadcast we made: the steady round rebroadcasts it until it is
/// mined (the first round after start, then every [`REBROADCAST_SECS`] —
/// P5-FX-011, the owner's D8); dropped 48 h after the last sighting.
#[derive(Clone, Debug)]
pub struct OwnTx {
    /// The broadcast tx (bytes only — no key material, AGENTS rule 8).
    pub tx: RawTx,
    /// When we first broadcast it (unix seconds).
    pub first_seen: u64,
    /// Last time any peer relayed it back (the 48 h clock restarts here).
    pub last_seen: u64,
    /// P6-AS4-f1: a create a peer refused on a re-send. Never sent again in
    /// this session; everything else (the 48 h drop that frees its coins, the
    /// watch on its block) goes on.
    pub refused: bool,
}

/// Own-tx registry. B3-2's `Broadcaster` does the actual broadcasting;
/// this owns the rebroadcast bookkeeping (which txs are still owed) and
/// the 48 h drop (B4-2).
#[derive(Default)]
pub struct OwnTxs {
    entries: HashMap<Txid, OwnTx>,
}

impl OwnTxs {
    /// Record an own broadcast. Returns `true` when this is a new txid
    /// (callers emit the `OwnBroadcast` ledger fact on new ones only).
    pub fn register(&mut self, tx: &RawTx, now: u64) -> bool {
        let id = tx.txid();
        if self.entries.contains_key(&id) {
            return false;
        }
        self.entries.insert(
            id,
            OwnTx {
                tx: tx.clone(),
                first_seen: now,
                last_seen: now,
                refused: false,
            },
        );
        true
    }

    /// A peer relayed one of our txids back — the 48 h clock restarts.
    pub fn mark_seen(&mut self, id: Txid, now: u64) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.last_seen = now;
        }
    }

    /// The tx mined — stop rebroadcasting it.
    pub fn mined(&mut self, id: Txid) {
        self.entries.remove(&id);
    }

    /// `true` while `id` is still an unmined own tx.
    pub fn is_tracked(&self, id: Txid) -> bool {
        self.entries.contains_key(&id)
    }

    /// P6-X80: when `id` was first recorded (a send reloaded from the
    /// wallet file keeps its row's time); `None` when it is not tracked.
    pub fn first_seen(&self, id: Txid) -> Option<u64> {
        self.entries.get(&id).map(|e| e.first_seen)
    }

    /// P6-AS4-f1: a peer refused this create on a re-send. It leaves the
    /// rebroadcast set ([`OwnTxs::unmined`]) and nothing else.
    pub fn refused(&mut self, id: Txid) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.refused = true;
        }
    }

    /// Whether [`OwnTxs::unmined`] has anything.
    pub fn any_unmined(&self) -> bool {
        self.entries.values().any(|e| !e.refused)
    }

    /// Every unmined own tx that may be re-sent (the rebroadcast set, txid
    /// order not stable).
    pub fn unmined(&self) -> Vec<(Txid, RawTx)> {
        self.entries
            .values()
            .filter(|e| !e.refused)
            .map(|e| (e.tx.txid(), e.tx.clone()))
            .collect()
    }

    /// Own txs whose last sighting is ≥ [`OWN_DROP_SECS`] ago (PLAN §5.9).
    pub fn due_for_drop(&self, now: u64) -> Vec<Txid> {
        self.entries
            .iter()
            .filter(|(_, e)| now.saturating_sub(e.last_seen) >= OWN_DROP_SECS)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Remove a dropped tx from the registry.
    pub fn drop(&mut self, id: Txid) {
        self.entries.remove(&id);
    }

    /// Number of tracked own txs.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ---------------------------------------------------------------------------
// the runtime

/// The tip facts the runtime holds (drives the ledger `Tip` event and the
/// `Gone → Mined` mapping).
#[derive(Clone, Copy, Debug)]
pub struct TipState {
    /// Current tip height.
    pub height: u64,
    /// Current tip hash (wire/internal byte order).
    pub hash: Hash256,
    /// Highest contiguous header with verified PoW.
    pub pow_verified_through: u64,
    /// In-force ChainLock height.
    pub chainlocked_height: Option<u64>,
    /// Whether the pass or round that established the current tip was
    /// agreed by the connected peers (P5-FX-028a-F1: reported on
    /// `Event::Tip`; an unagreed tip pauses Final by depth, P3-H4).
    pub agreed: bool,
}

impl TipState {
    /// No tip yet (the runtime's initial state).
    pub const fn empty() -> Self {
        Self {
            height: 0,
            hash: Hash256::ZERO,
            pow_verified_through: 0,
            chainlocked_height: None,
            agreed: false,
        }
    }
}

/// Electrum fast-restore configuration (P4-A1-3, PLAN §5.11 decision 4):
/// the servers to try, in order, and the optional SOCKS5 proxy URL they
/// are reached through. Mirrors `CoreConfig.{electrum_servers, socks5}`.
#[derive(Clone, Debug)]
pub struct ElectrumConfig {
    /// `host:port` server entries, tried in order (the curated
    /// `x1/x2.raptoreum.com:50002` behind `restore --fast`, or
    /// `--electrum` overrides).
    pub servers: Vec<String>,
    /// SOCKS5 proxy URL (`socks5://host:port`); `None` connects direct.
    pub socks5: Option<String>,
}

/// The header store as the proof layer's [`rl_electrum::HeldHeaders`]
/// (decision 1): a height inside `[base, tip]` answers from
/// `headers.dat`; anything else is `None`. Mutex-wrapped because the
/// dat reads are `&mut`.
struct StoreHeldHeaders {
    store: std::sync::Mutex<Store>,
}

impl rl_electrum::HeldHeaders for StoreHeldHeaders {
    fn base(&self) -> u64 {
        self.store
            .lock()
            .ok()
            .map(|s| s.dat.base_height())
            .unwrap_or(0)
    }

    fn tip(&self) -> u64 {
        match self.store.lock().ok().and_then(|s| s.dat.tip_height()) {
            Some(t) => t,
            None => self.base(),
        }
    }

    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.store.lock().ok()?.dat.read_at(height)
    }
}

/// Error classes of the Electrum exchange (P4-A1-3 decision 2). Every
/// class yields the same outcome: a `CoreWarning::ElectrumDisagreement`
/// and the P2P scan running as today — nothing Electrum said is kept.
/// Carries no secrets (rule 8): server names, heights and digests.
#[derive(Clone, Debug)]
enum FastRestoreError {
    /// Every configured server was unreachable (or unparseable).
    Unreachable(String),
    /// A reachable server's tip header disagrees with ours.
    TipMismatch(String),
    /// A reply failed verification against what we hold.
    Unproven(rl_electrum::Unproven),
    /// The other server's statuses differ (the completeness cross-check).
    Disagreed(String),
    /// P6-X113: out of time — the exchange's deadline or a reply's read
    /// timeout ([`ELECTRUM_TOO_SLOW`]).
    TooSlow(String),
    /// P6-X121: a history refused as too long ([`HISTORY_TOO_LARGE`]): our own
    /// cap or the server's "history too large" reply.
    HistoryTooLarge(String),
    /// Another transport, JSON or decode failure mid-exchange.
    Exchange(String),
}

impl FastRestoreError {
    /// The class of a client failure at `what`.
    fn from_client(what: &str, e: rl_electrum::ElectrumError) -> Self {
        match e {
            rl_electrum::ElectrumError::Unproven(u) => Self::Unproven(u),
            e @ rl_electrum::ElectrumError::Timeout => Self::TooSlow(format!("{what}: {e}")),
            // P6-X121: our cap, or the server's own reply saying it.
            e @ rl_electrum::ElectrumError::HistoryTooLarge { .. } => {
                Self::HistoryTooLarge(format!("{what}: {e}"))
            }
            rl_electrum::ElectrumError::Rpc { code, message }
                if message.to_ascii_lowercase().contains("history too large") =>
            {
                Self::HistoryTooLarge(format!("{what}: {message} (code {code})"))
            }
            e => Self::Exchange(format!("{what}: {e}")),
        }
    }

    /// How much the class says: a server that told something else than we hold
    /// (or than the other server) is never hidden behind a later server's
    /// failure, nor (P6-X121) a too long history behind a slow or broken one.
    fn weight(&self) -> u8 {
        match self {
            Self::TipMismatch(_) | Self::Unproven(_) | Self::Disagreed(_) => 2,
            Self::HistoryTooLarge(_) => 1,
            Self::TooSlow(_) | Self::Exchange(_) | Self::Unreachable(_) => 0,
        }
    }

    /// The reported error after `next`: the latest one, unless the one before
    /// it says more.
    fn after(last: Option<Self>, next: Self) -> Self {
        match last {
            Some(last) if last.weight() > next.weight() => last,
            _ => next,
        }
    }

    /// P6-X113: the log's line for one failed try of `server`. The text a
    /// server or a proof check wrote can name a txid or a scripthash (or
    /// the cut-off start of one): every long word and every longer mix of
    /// letters and digits is masked, anything but plain ASCII dropped, and
    /// the line is capped.
    fn log_line(&self, server: &str) -> String {
        let mut reason = String::new();
        let text = self.to_string();
        for word in text.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
            let letters = word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            let digit = letters.bytes().any(|b| b.is_ascii_digit());
            let alpha = letters.bytes().any(|b| b.is_ascii_alphabetic());
            if letters.len() >= LOG_WORD_MAX || (letters.len() >= LOG_MIXED_MAX && digit && alpha) {
                reason.push_str("<...>");
                reason.push_str(&word[letters.len()..]);
            } else {
                reason.push_str(word);
            }
        }
        let reason: String = reason
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .take(LOG_REASON_MAX)
            .collect();
        format!("spv: electrum fast restore from {server} failed: {reason}")
    }
}

/// Where a logged reason's words are masked: an address is 34 characters,
/// a hash 64 ([`FastRestoreError::log_line`]).
const LOG_WORD_MAX: usize = 20;

/// The same for a word that mixes letters and digits (the cut-off start of
/// a hash in a quoted reply).
const LOG_MIXED_MAX: usize = 8;

/// The longest logged reason.
const LOG_REASON_MAX: usize = 300;

impl std::fmt::Display for FastRestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(d) => write!(f, "{ELECTRUM_UNREACHABLE}: {d}"),
            Self::TipMismatch(d) => write!(f, "electrum tip disagreement: {d}"),
            Self::Unproven(u) => write!(f, "{u}"),
            Self::Disagreed(d) => write!(
                f,
                "{ELECTRUM_EXCHANGE_FAILED}: {ELECTRUM_CROSS_CHECK_DISAGREED}: {d}"
            ),
            Self::TooSlow(d) => write!(f, "{ELECTRUM_TOO_SLOW}: {d}"),
            Self::HistoryTooLarge(d) => write!(f, "{HISTORY_TOO_LARGE}: {d}"),
            Self::Exchange(d) => write!(f, "{ELECTRUM_EXCHANGE_FAILED}: {d}"),
        }
    }
}

/// One SPV runtime inside Core (PLAN §5.2).
///
/// Construction is one instance per running [`crate::api::Core`]: the SPV
/// side behind [`SpvSide`] (in-memory fake in tests), the wallet side
/// behind [`WalletWatch`], the broadcaster is B3-2's. Every ledger
/// mutation goes through [`Ledger::apply`] (one SQLite transaction per
/// event, B1); every applied event also emits `BalanceChanged` so the
/// B4-1 query layer and the frozen api stay in sync.
pub struct SpvRuntime {
    chain: Chain,
    side: Arc<dyn SpvSide>,
    broadcaster: Option<Arc<dyn Broadcaster>>,
    events: broadcast::Sender<Event>,
    /// The shared bus (stream + cached snapshot, P3-B4-3): attached by
    /// [`Self::with_bus`] when the runtime is built inside `Core`
    /// (`ensure_spv`); standalone runtimes (tests) emit through the plain
    /// sender from [`Self::new`] instead.
    bus: Option<Arc<EventBus>>,
    /// Connected-peer count (P3-B4-3 `PeersChanged`): the side's
    /// handshaken peers ARE the phase's working peers, so every peer-facts
    /// publication refreshes this counter — `publish_peers` in the steady
    /// rounds and `publish_peers_startup` in the header/finality/scan
    /// phases (P6-W13). Shared `Arc` so the out-of-slot free function
    /// updates the same counter; also feeds `SyncProgress.peers`.
    peers: Arc<AtomicU32>,
    /// Unix-seconds clock (inject for the 48 h drop test); `Send` because
    /// the runtime lives inside the process slot's `Mutex`.
    clock: Box<dyn Fn() -> u64 + Send>,
    /// P7-S8-7 (item 4): the batch being flushed carried a `ScanDone` —
    /// its marker sits at the top, so its balance computation is never
    /// throttled (it settles the owed one with it).
    batch_done: bool,
    /// P7-S8-7 (item 4): a throttled flush owes its `BalanceChanged`; the
    /// paths that end a scan, a round, a stop, a lock or an error settle
    /// it first ([`Self::settle_owed_balances`]).
    balance_owed: bool,
    /// P7-S8-7 (item 4): [`Self::balance_clock`] milliseconds when the
    /// last computed `BalanceChanged` went out (`None` = not yet).
    last_balance_at: Option<i64>,
    /// P7-S8-7 (item 4): the millisecond clock the balance throttle runs
    /// on — injected by the throttle test; production is wall milliseconds.
    balance_clock: Box<dyn Fn() -> i64 + Send>,
    started: bool,
    next_phase: Phase,
    tip: TipState,
    /// Last SML-verified block height (phase 2 output).
    sml_last: u64,
    /// PLAN §5.7 live mode (phase 4 output).
    cl_live: bool,
    /// P5-FX-017b (Fable 017 D2): the best-effort finality chain (SML →
    /// sporks → ChainLock) failed — at startup or a steady round — and
    /// its retry runs each steady round until it recovers, backed off by
    /// the driver's shared pacer (P5-FX-017c-F1: the `"finality"` phase
    /// key, 5 s doubling to a 2 min ceiling). While down: `cl_live` is
    /// false, the ChainLock height is unknown, and `Locked` events are
    /// ignored (an unverifiable lock isn't a lock — the row stays
    /// Pending or counts confirmations); Final comes from proof-of-work
    /// depth alone.
    finality_down: bool,
    /// One `FinalityUnavailable` warning per outage, not per retry: set
    /// at the first failed phase, cleared when the chain recovers (a
    /// later failure warns again).
    finality_warned: bool,
    /// The last failing finality phase and its user-safe error
    /// (P5-FX-017c-F1, for the steady retry's `SyncProgress` report;
    /// cleared on recovery).
    finality_fail: Option<(&'static str, String)>,
    /// P6-X65 (X45-d1 review C2): the appeared wallet's attach failed
    /// ([`Self::attach_appeared_wallet`]: its ledger could not be opened or
    /// handed the tip — a write-locked or failing wallet db) and no attach
    /// has succeeded since. The first failure of a spell sends the one
    /// [`ATTACH_FAILED_WARNING`]; while set, no `Sync` reads synced (see
    /// [`Self::emit_sync`]). Cleared by the next attach that succeeds.
    attach_failing: bool,
    /// The driver's shared pacing — pacer + clock (P5-FX-017c-F1): the
    /// steady finality retry runs on the same pacer as the startup loop
    /// (the `"finality"` phase key), reports the outage in
    /// `SyncProgress`, and is reset by [`Self::finality_recovered`].
    /// `None` on standalone runtimes (tests, driver-less `Core`s): the
    /// retry keeps the legacy every-round shape and never reports.
    pacing: Option<crate::driver::Pacing>,
    /// The current watch set (grows with the wallet, spec 13 + §5.8).
    watch: WatchSet,
    /// Own unmined txs (rebroadcast registry + 48 h drop).
    own: OwnTxs,
    /// Mempool txs we hold full bytes for — the `Gone → Mined` mapping.
    mempool_txs: HashMap<Txid, RawTx>,
    /// P6-V43: txs whose [`ONE_PEER_HINT`] this process already showed
    /// (each mempool round re-reports a still-unverified payment).
    one_peer_hinted: HashSet<Txid>,
    /// The wallet's ledger (`None` until a wallet exists; events still
    /// drive tip state without it).
    ledger: Option<Ledger>,
    /// The wallet database path — the scan-start/resume settings table
    /// (`scan_from`, `scanned_height`, `birthday`; P3-B4-7). `None` on
    /// standalone test runtimes without a wallet.
    wallet_db: Option<PathBuf>,
    /// The chain directory (`headers.dat` + `chain.sqlite`) — birthday
    /// resolution reads the stored headers from here (P3-B4-7).
    chain_dir: Option<PathBuf>,
    /// Electrum fast restore (P4-A1-3, PLAN §5.11): set by `ensure_spv`
    /// when `CoreConfig.electrum_enabled`, or by [`Self::with_electrum`]
    /// in tests. `None` keeps the P2P-only scan.
    electrum: Option<ElectrumConfig>,
    /// P6-V31 (the owner, 11-22): the TLS key pin policy every Electrum
    /// connection of this runtime uses (trust on first use per server,
    /// PLAN §5.11). `ensure_spv` opens the data dir's pin file; the default
    /// keeps the same rule in memory (test runtimes without a data dir).
    electrum_pins: Arc<crate::electrum_pins::ElectrumPins>,
    /// P6-V31: (server, offered key) pairs whose refused-key sentence this
    /// runtime already emitted (once per pair per runtime — P6-X08: a third
    /// key offered after the user trusted a second one is warned again; a
    /// refused server is otherwise handled exactly like an unreachable one).
    cert_refusals_warned: std::sync::Mutex<BTreeSet<(String, String)>>,
    /// P5-FX-016e (RESTORE-R F1): this runtime's Electrum fast restore
    /// was attempted once and failed — from now on the scan phase runs
    /// the P2P fallback as 016b designed it without re-running the
    /// exchange on every coverage-gate retry (a persistent disagreement
    /// or outage would otherwise delay the fallback by the whole
    /// exchange deadline each round; every retry's header phase asks for
    /// the full cover and extends the store, and the gate admits the
    /// scan once the store covers the start). A fresh process starts
    /// `false`: there the accelerator gets one more best-effort try.
    fast_restore_failed: bool,
    /// P6-X113: the exchange's base budget, [`ELECTRUM_EXCHANGE_DEADLINE`]
    /// outside the tests.
    electrum_exchange_base: Duration,
    /// P6-X69e: the fast restore succeeded in this process: the history
    /// below the resume point is proven and booked, not scanned by a pass
    /// that was cut (see [`Self::widened_floor`]).
    fast_restored: bool,
    /// P6-X98 (X69f review C2): this process's scan phase ended complete: at
    /// the tip, nothing withheld, no floor. The history below the marker was
    /// covered with the window of that moment (see [`Self::widened_floor`]).
    scan_covered: bool,
    /// P4F-5 decision 1: asset ids that reached a `Verified` row through
    /// the sync-side resolver during this runtime's life — the sync
    /// summary reports the count (`resolved N asset(s)`).
    assets_resolved: u32,
    /// P4F-5 decision 1: last attempt time (wall clock, seconds) per
    /// asset id for the sync-side resolver — a failed asset is retried
    /// at most every [`ASSET_RESOLVE_RETRY_SECS`].
    asset_resolve_last: HashMap<String, u64>,
    /// Fable 024: asset ids whose resolution failure already warned
    /// during this runtime's life — one plain warning per asset per
    /// session, never the every-retry toast again.
    asset_warned_once: BTreeSet<String>,
    /// P4-B1-F5 decision 3: the full-block provider for the hidden-tx
    /// confirmation pass (production: wired by `wire_live_side`; unit
    /// tests: a fake via [`Self::with_hidden_fetcher`]).
    hidden_fetcher: Option<Arc<dyn HiddenBlockFetcher>>,
    /// P4-B1-F5 decision 2: txid → the tip height at first sight (the
    /// lower bound of its confirmation range; session-start txs fall back
    /// to the wallet's floor).
    hidden_start: HashMap<Txid, u64>,
    /// P4-B1-F5 decision 2: heights already fetched this session — each
    /// height is fetched at most once.
    hidden_fetched: BTreeSet<u64>,
    /// P6-X98 (X69f review C1): the full blocks from this height up were read
    /// while a growth floor stood, or by the batch that grew the window. The
    /// re-check may still find a coin they spend, so they count as unchecked
    /// and are read once more when no floor stands. Until then they are not
    /// asked for again.
    hidden_reread_from: Option<u64>,
    /// P6-X123: the mainnet heights whose blocks hold a hidden tx, up to the
    /// list's end; `None` on a chain without a list.
    hidden_list: Option<Arc<HiddenList>>,
    /// P6-X123: every tail height at or below this one is checked
    /// ([`Self::hidden_checked`]), so no pass walks a long tail twice. Only
    /// ever too low, never too high: whatever unchecks a height lowers it.
    tail_checked: u64,
    /// Fable F18 (P4-A4-2): the stored tip's ancestry snapshot — the
    /// last [`TIP_ANCESTRY_WINDOW`] `(height, hash)` pairs of the stored
    /// chain, taken from the header store when the tip was last applied.
    /// The `Tip`-arm ancestry walk places a new tip against these: a
    /// reorg on a longer replacement branch is detected even when the
    /// side did not report it with an explicit `Reorg` — after the
    /// side's fork follow truncated the old chain out of the store, the
    /// meeting point is only recoverable from this snapshot.
    tip_window: Vec<(u64, Hash256)>,
    /// Fable F18 (P4-A4-2): the fork height the last `Tip`'s ancestry
    /// walk detected (a reorg the side did not report with an explicit
    /// `Reorg`). Consumed by [`Self::pump`] to cap the persisted scan
    /// resume point — the same cap the explicit-`Reorg` path takes via
    /// `fork_at`.
    reorg_fork: Option<u64>,
    /// P6-X03 (finding 213): a fork rewind of `scanned_height` that could
    /// not be written. The round that hit it stopped; every later round
    /// retries the rewind FIRST and scans nothing until it is on disk (the
    /// side has already followed the fork, so no second `Reorg` would ask
    /// for it again).
    pending_rewind: Option<u64>,
    /// P6-X15: the held rewind is (also) a growth rollback, which sets an
    /// UNSET marker too ([`Self::rollback_scanned_height`]).
    pending_rollback: bool,
    /// P6-X52b (X34 review C6): the steady round's coverage gate held a
    /// scan, so the side was asked to extend its header store down. Once
    /// that scan has reached the tip the store is pruned again
    /// ([`Self::prune_after_pump_scan`]); a restart forgets this, and the
    /// startup scan's own prune then does the job.
    prune_owed: bool,
    /// P6-X19: the wallet db's `scan_growth_floor` key as this runtime last
    /// read or wrote it (`None`: not read yet). Only this runtime writes
    /// the key, so one read per wallet db is enough.
    growth_floor: Option<Option<u64>>,
    /// P6-X19: a growth floor that could not be written. The round that
    /// hit it stopped; the next round writes it before anything else (the
    /// held fork rewind's shape).
    pending_growth_floor: Option<u64>,
    /// Fable 016 (D3): the header store's base while a scan start sits
    /// below it — set when the scan's coverage gate refuses to run,
    /// cleared once the scan runs from covered ground. While set, the
    /// driver retries (the header pass keeps extending the store down)
    /// and nothing reports synced: `SyncProgress.uncovered_below`
    /// carries it to the CLI line and the GUI pill.
    uncovered_below: Option<u64>,
    /// P6-X34: `uncovered_below` was set by the steady round's coverage
    /// gate ([`Self::hold_uncovered`]) — a later round clears it again
    /// once the store covers every scan start it asks about.
    pump_uncovered: bool,
    /// P6-X34: the highest chain top a held scan was measured against,
    /// while the hold lasts (0 otherwise). A `Reorg` lowers `tip` to the
    /// fork, and no `Tip` may follow for a while; the round's gate keeps
    /// measuring against this top, so a start it held does not slip
    /// through as "past the tip" in the next round.
    uncovered_top: u64,
    /// P6-X34: the cover this pump round already asked the side for
    /// (the refresh before the header pass), so a hold in the same
    /// round does not ask it twice.
    round_cover: Option<u64>,
    /// P6-X52a (X34 review A-C3): this pump round found a wallet that
    /// appeared since the last one (the runtime's watch is still empty,
    /// the wallet's is not). Its scan has not said anything yet, so a
    /// `Tip` in this round reports `Scanning` from 0, not `SteadyState`:
    /// the restore screen settles on the first Sync at the target height
    /// and would route Home before the appear scan (or its hold) spoke.
    /// Set after the side's round, cleared at the round's end.
    appear_round: bool,
    /// P6-X80 (X45b-d1 review C2): the attach of a wallet that appeared
    /// while the app runs put own sends back into the rebroadcast registry
    /// with their old times, and that round's mempool step ran with the
    /// old, empty watch: nothing has looked whether peers still hold
    /// them. While set, [`Self::tick`] drops nothing (a send older than
    /// 48 h that peers still relay would be dropped and its coins freed).
    /// Cleared after a mempool step with a non-empty watch: the next pump
    /// round's, or the startup's Mempool phase.
    mempool_look_owed: bool,
    /// P6-X52a (X34 review L-C5): the round that cleared a coverage hold
    /// said `Scanning` because the scan had not reached the tip (its scan
    /// step fell short). The side's later batches emit no Sync of their
    /// own, so the first round whose batches move the marker says where
    /// the scan stands; cleared once it says `SteadyState`.
    scan_sync_owed: bool,
    /// P6-X69: a growth re-check ran (startup or this round); the round's
    /// end then says where the scan stands (`emit_steady`).
    recheck_ran: bool,
    /// Review r1 C6: step 2 moved the marker in a round that owes a word
    /// on where the scan stands; said at the round's END, after the growth
    /// block and the re-check (a `SteadyState` said right after step 2
    /// could come before the floor that round's coins store). Kept across
    /// a round that fails in between: the next round's end says it.
    steady_owed_at_round_end: bool,
    /// Review r1 C9: the pass-cap warning was said for the standing
    /// re-check; cleared when a re-check completes.
    recheck_cap_warned: bool,
    /// P6-X69: the tip before the running steady round's header step, for
    /// the `Tip` event's "is the scan behind?" answer (`None` outside a
    /// round).
    round_prev_tip: Option<u64>,
    /// P4-B1-F6 decision 1: this session's scan range `(floor, tip]`,
    /// frozen at scan start (the Scan phase of [`Self::startup`]), where
    /// `floor` is the persisted `scanned_height` (or the fresh-wallet
    /// floor `scan_start() − 1`). `None` before the Scan phase — and for
    /// standalone test runtimes, which set it directly. A successful
    /// Electrum fast restore clears it: the server proved every watched
    /// scripthash's full history, so no full-block tail remains — unless
    /// the accepted server lagged us by 1-2 blocks (P4F-6-F1), when it
    /// keeps the span above the server's tip: those blocks were not in
    /// its history.
    catchup_range: Option<(u64, u64)>,
    /// P4-B1-F6 decision 1: the full-block catch-up window in blocks
    /// (CATCHUP_FULL_BLOCKS in production; unit tests shrink it to
    /// exercise the over-window warning).
    catchup_window: u64,
    /// P4-B1-F6 decision 1: the over-window warning is emitted once per
    /// session — the plan runs on every pass of the sync loop.
    catchup_warned: bool,
    /// P5-FX-011 (Fable 011): the last published peer summary — a
    /// round or startup phase emits `PeersChanged` only when it changes
    /// (the live side's handshake count is otherwise steady between
    /// rounds).
    peer_summary: PeerSummary,
    /// P6-W13: the wall time of this phase's last `PeersChanged` — the
    /// startup publisher's throttle ([`PEERS_CHANGED_THROTTLE`]); the
    /// steady round's publisher has its own change-only rule and never
    /// reads this.
    last_startup_peer_publish: Option<Instant>,
    /// P5-FX-011: below the limit and already warned — `LowPeers` fires
    /// once per dip, not every round; cleared when the count recovers
    /// to the limit (the next dip warns again).
    low_peers_dip: bool,
    /// P5-FX-011 (the owner's D8): the driver-clock time of the last
    /// rebroadcast attempt (`None` before the first — the first steady
    /// round is always due). The timer, not a peer arrival, drives it.
    last_rebroadcast: Option<Instant>,
    /// P5-FX-011: the configured outbound slot count
    /// (`CoreConfig.peer_limit`) — the `LowPeers` threshold and the
    /// `limit` of the published summary. `ensure_spv` applies it;
    /// standalone runtimes (tests) stay 0, so `LowPeers` never fires
    /// for them (`connected < 0` is impossible).
    peer_limit: u32,
    /// P6-A2g (Fable 022 item 2): the open scan batch — the txids
    /// booked since [`Self::apply_scan_batch`] opened it. While `Some`,
    /// [`Self::apply_ledger`] still applies each event but defers the
    /// balance computation and every emission to the batch's close: one
    /// `BalanceChanged` per batch instead of one per booked tx (a
    /// restore booking n txs did n full balance computations and pushed
    /// 2n events through the channel). `None` outside a batch — and on
    /// every exit of `apply_scan_batch`, including an error mid-batch
    /// (the partial batch is flushed best-effort first).
    scan_batch: Option<Vec<Txid>>,
    /// P6-V41a (finding 057 item 2): `watch.hash160s` as a set, kept in
    /// step by [`Self::set_watch`] — the membership tests on every scanned
    /// output were `Vec::contains` scans of the whole window.
    watch_members: HashSet<Hash160>,
    /// P6-V41a (finding 057 item 3): a scan batch's one transaction is open
    /// on the ledger's connection ([`Self::begin_batch_tx`]): its ledger
    /// events and its resume marker commit together at
    /// [`Self::commit_batch_tx`].
    batch_tx_open: bool,
}

/// P4-B1-F5 decision 2 + P4-B1-F6 decision 2: one planned pass of the
/// hidden-tx confirmation — the heights still to fetch this session,
/// each paired with the STORED block hash the fetched block is proved
/// against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenCatchupPlan {
    /// `(height, stored block hash)` pairs, ascending — every height in
    /// the waiting txs' ranges and in the full-block catch-up tail, minus
    /// the ones already fetched this session (one height, one fetch).
    pub heights: Vec<(u64, Hash256)>,
    /// P6-X123: how many of them the first slice takes: every listed height
    /// and what follows, `HIDDEN_SLICE` in all. The listed part stays in
    /// one slice because each find leaves a growth floor and the tail above it
    /// waits for that floor's re-check: one slice, one re-check.
    pub first: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Headers,
    Sml,
    Sporks,
    Chainlock,
    Scan,
    Mempool,
    Steady,
}

/// One status in the completeness cross-check's bursts (P4F-7,
/// finding 010).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CrossStatus<'a> {
    /// `null` — an empty history (the live ElectrumX shape).
    Empty,
    /// A status hash string.
    Hash(&'a str),
    /// Neither a string nor null — malformed, untrusted.
    Malformed,
}

/// Decode one `blockchain.scripthash.subscribe` burst reply into a
/// [`CrossStatus`].
fn cross_status(v: &Value) -> CrossStatus<'_> {
    match v {
        Value::Null => CrossStatus::Empty,
        Value::String(s) => CrossStatus::Hash(s.as_str()),
        _ => CrossStatus::Malformed,
    }
}

impl SpvRuntime {
    /// Assemble a runtime. `clock` is unix seconds (inject for the 48 h
    /// drop test). `ledger` is the wallet's ledger, opened by the caller
    /// (`None` while no wallet exists — SPV facts still drive the tip,
    /// they just skip the ledger until one appears).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        side: Arc<dyn SpvSide>,
        broadcaster: Option<Arc<dyn Broadcaster>>,
        events: broadcast::Sender<Event>,
        clock: Box<dyn Fn() -> u64 + Send>,
        ledger: Option<Ledger>,
    ) -> Self {
        Self {
            chain,
            side,
            broadcaster,
            events,
            bus: None,
            peers: Arc::new(AtomicU32::new(0)),
            clock,
            batch_done: false,
            balance_owed: false,
            last_balance_at: None,
            balance_clock: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            }),
            started: false,
            next_phase: Phase::Headers,
            tip: TipState::empty(),
            sml_last: 0,
            cl_live: false,
            finality_down: false,
            finality_warned: false,
            finality_fail: None,
            attach_failing: false,
            pacing: None,
            watch: WatchSet::default(),
            own: OwnTxs::default(),
            mempool_txs: HashMap::new(),
            one_peer_hinted: HashSet::new(),
            ledger,
            wallet_db: None,
            chain_dir: None,
            electrum: None,
            electrum_pins: Arc::new(crate::electrum_pins::ElectrumPins::in_memory()),
            cert_refusals_warned: std::sync::Mutex::new(BTreeSet::new()),
            fast_restore_failed: false,
            electrum_exchange_base: ELECTRUM_EXCHANGE_DEADLINE,
            fast_restored: false,
            scan_covered: false,
            assets_resolved: 0,
            asset_resolve_last: HashMap::new(),
            asset_warned_once: BTreeSet::new(),
            hidden_fetcher: None,
            hidden_start: HashMap::new(),
            hidden_fetched: BTreeSet::new(),
            hidden_reread_from: None,
            hidden_list: match chain {
                Chain::Mainnet => Some(HiddenList::mainnet()),
                Chain::Regtest => None,
            },
            tail_checked: 0,
            tip_window: Vec::new(),
            reorg_fork: None,
            pending_rewind: None,
            pending_rollback: false,
            prune_owed: false,
            growth_floor: None,
            pending_growth_floor: None,
            uncovered_below: None,
            pump_uncovered: false,
            uncovered_top: 0,
            round_cover: None,
            appear_round: false,
            mempool_look_owed: false,
            scan_sync_owed: false,
            recheck_ran: false,
            steady_owed_at_round_end: false,
            recheck_cap_warned: false,
            round_prev_tip: None,
            catchup_range: None,
            catchup_window: CATCHUP_FULL_BLOCKS,
            catchup_warned: false,
            peer_summary: PeerSummary {
                connected: 0,
                limit: 0,
                distinct_subnets: 0,
            },
            low_peers_dip: false,
            last_rebroadcast: None,
            last_startup_peer_publish: None,
            peer_limit: 0,
            scan_batch: None,
            watch_members: HashSet::new(),
            batch_tx_open: false,
        }
    }

    /// Attach the shared event bus (P3-B4-3): from now on every emitted
    /// [`Event`] also updates the cached snapshot behind
    /// `Core::snapshot`. `ensure_spv` attaches the runtime's bus right
    /// after construction; standalone runtimes (tests) may skip this —
    /// they keep emitting through the plain sender from [`Self::new`].
    pub fn with_bus(mut self, bus: Arc<EventBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Attach the driver's shared pacing (P5-FX-017c-F1): `ensure_spv`
    /// hands the registered [`crate::driver::Pacing`] to the runtime it
    /// builds; standalone runtimes (tests) stay `None` — their finality
    /// retry then runs every round, as before.
    #[must_use]
    pub(crate) fn with_finality_pacing(mut self, pacing: Option<crate::driver::Pacing>) -> Self {
        self.pacing = pacing;
        self
    }

    /// Attach the configured outbound slot count (P5-FX-011): the
    /// `LowPeers` threshold and the `limit` of the published
    /// [`PeerSummary`] — `ensure_spv` passes `CoreConfig.peer_limit`;
    /// standalone runtimes (tests) stay 0 (no `LowPeers` possible).
    #[must_use]
    pub(crate) fn with_peer_limit(mut self, limit: u32) -> Self {
        self.peer_limit = limit;
        self
    }

    /// The wallet database path (scan-start/resume settings: `scan_from`,
    /// `scanned_height`, `birthday` — P3-B4-7). `ensure_spv` wires the
    /// runtime's wallet db (absent → `None`); standalone runtimes (tests)
    /// stay `None`.
    #[must_use]
    pub fn with_wallet_db(mut self, path: Option<PathBuf>) -> Self {
        self.wallet_db = path;
        self
    }

    /// The chain directory (`headers.dat` + `chain.sqlite`) — birthday
    /// resolution reads the stored headers from here (P3-B4-7).
    #[must_use]
    pub fn with_chain_dir(mut self, path: PathBuf) -> Self {
        self.chain_dir = Some(path);
        self
    }

    /// P7-S8-7 (item 4): the millisecond clock the scan-batch balance
    /// throttle runs on. Production keeps the wall-clock default from
    /// [`Self::new`]; the throttle test injects a scripted one so a
    /// twenty-batch catch-up is decided by the injected numbers, never
    /// by the machine's speed.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn with_balance_clock(mut self, f: Box<dyn Fn() -> i64 + Send>) -> Self {
        self.balance_clock = f;
        self
    }

    /// Enable the verified-Electrum fast restore (P4-A1-3): a fresh
    /// wallet (no persisted `scanned_height`) takes its scan from the
    /// server's proven history instead of a full P2P range scan, with
    /// the P2P scan as the fallback. `None` (the default) keeps the
    /// P2P-only path.
    #[must_use]
    pub fn with_electrum(mut self, cfg: Option<ElectrumConfig>) -> Self {
        self.electrum = cfg;
        self
    }

    /// P6-X113: a short base budget for the fast restore's exchange, so a
    /// test can outlast it without a minute's wait.
    #[doc(hidden)]
    #[must_use]
    pub fn with_electrum_exchange_base(mut self, base: Duration) -> Self {
        self.electrum_exchange_base = base;
        self
    }

    /// P6-V31: the TLS key pin policy for this runtime's Electrum
    /// connections (`ensure_spv` passes the data dir's pin file; the
    /// default is the same rule in memory).
    #[must_use]
    pub fn with_electrum_pins(mut self, pins: Arc<crate::electrum_pins::ElectrumPins>) -> Self {
        self.electrum_pins = pins;
        self
    }

    /// P4-B1-F5 decision 3: attach the full-block provider. Unit tests
    /// pass a fake; `ensure_spv` attaches the production fetcher from the
    /// wired slot (see [`set_hidden_fetcher`]).
    pub fn with_hidden_fetcher(mut self, fetcher: Option<Arc<dyn HiddenBlockFetcher>>) -> Self {
        self.hidden_fetcher = fetcher;
        self
    }

    /// P4-B1-F6 decision 1: freeze the full-block catch-up range
    /// `(floor, tip]` (production sets it in the Scan phase of
    /// [`Self::startup`]; unit tests set it directly, e.g. `(0, 3)`).
    ///
    /// P4-B1-F11 decision 2: the same contract as the Scan phase's
    /// freeze — extend the floor down to a previous session's unfetched
    /// tail (`catchup_unchecked_from`) and persist the lowest planned
    /// tail height, so a killed process leaves it set. A `None`
    /// (the fast-restore shape) clears the key with the range.
    #[must_use]
    pub fn with_catchup_range(mut self, range: Option<(u64, u64)>) -> Self {
        let Some((floor, tip)) = range else {
            self.catchup_range = None;
            self.persist_catchup_unchecked();
            return self;
        };
        let floor = self
            .catchup_unchecked_from()
            .map(|key| floor.min(key.saturating_sub(1)))
            .unwrap_or(floor);
        self.catchup_range = Some((floor, tip));
        self.tail_checked = floor;
        self.persist_catchup_unchecked();
        self
    }

    /// P6-X123, unit-test seam: the list of heights with a hidden tx, in place
    /// of the chain's own (`None`: a chain without one, which keeps the
    /// window).
    #[must_use]
    pub fn with_hidden_list(mut self, list: Option<HiddenList>) -> Self {
        self.hidden_list = list.map(Arc::new);
        if let Some((floor, _)) = self.catchup_range {
            self.tail_checked = floor;
            self.persist_catchup_unchecked();
        }
        self
    }

    /// P4-B1-F6 decision 1: the full-block catch-up window (blocks).
    /// CATCHUP_FULL_BLOCKS by default; unit tests pass a small number
    /// so the over-window warning is reachable.
    ///
    /// P4-B1-F11 decision 2: when called after the range froze,
    /// re-persists the tail key against the (possibly smaller) window.
    #[must_use]
    pub fn with_catchup_window(mut self, window: u64) -> Self {
        self.catchup_window = window;
        self.persist_catchup_unchecked();
        self
    }

    /// Unit-test seam: the watch set the Scan phase would have taken from
    /// the wallet (`hash160s` + unspent `outpoints`), so the full-block
    /// catch-up matching has something to match against.
    #[must_use]
    pub fn with_watch(mut self, watch: WatchSet) -> Self {
        self.set_watch(watch);
        self
    }

    /// P6-V41a (finding 057 item 2): adopt a watch set — the only writer of
    /// `watch`, so the membership set never drifts from it.
    fn set_watch(&mut self, watch: WatchSet) {
        self.watch_members = watch.hash160s.iter().copied().collect();
        self.watch = watch;
    }

    /// P6-V31: a connect error that is a pin refusal emits its plain
    /// sentence once per (server, offered key) (P6-X08; Settings → Network
    /// offers the trust step; the CLI prints it). The caller has already
    /// moved on to the next server, exactly as for an unreachable one.
    fn note_cert_refusal(&self, e: &rl_electrum::ElectrumError) {
        let Some(refused) = rl_electrum::CertRefused::from_error(e) else {
            return;
        };
        let first = self
            .cert_refusals_warned
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((refused.server().to_string(), refused.seen().to_string()));
        if first {
            self.emit(Event::Warning(CoreWarning::Message(
                crate::electrum_pins::refusal_sentence(refused),
            )));
        }
    }

    /// Emit one event: through the attached bus (cache + broadcast) or,
    /// for standalone runtimes, through the plain sender.
    fn emit(&self, ev: Event) {
        match &self.bus {
            Some(b) => b.emit(ev),
            None => {
                let _ = self.events.send(ev);
            }
        }
    }

    // -- accessors ----------------------------------------------------------

    /// The current tip facts.
    pub fn tip(&self) -> TipState {
        self.tip
    }

    /// The current watch set.
    pub fn watch(&self) -> &WatchSet {
        &self.watch
    }

    /// The own-tx registry.
    pub fn own(&self) -> &OwnTxs {
        &self.own
    }

    /// The wallet's ledger, if one is attached (the unit tests read its
    /// rows through this; the runtime keeps the field private otherwise).
    pub fn ledger(&self) -> Option<&Ledger> {
        self.ledger.as_ref()
    }

    /// `true` once the startup sequence reached steady state.
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Last SML-verified block height (phase 2 output).
    pub fn sml_last(&self) -> u64 {
        self.sml_last
    }

    /// PLAN §5.7 live mode (phase 4 output).
    pub fn chainlock_live(&self) -> bool {
        self.cl_live
    }

    // -- startup sequence (PLAN §5.2) ----------------------------------------

    /// Run the remaining startup phases in PLAN §5.2 order: the required
    /// chain is headers → scan → mempool → steady; the best-effort
    /// finality chain — SML → sporks → ChainLock — runs after headers and
    /// a failure does NOT stop the required chain (Fable 017 D2,
    /// P5-FX-017b): it skips straight to the scan, warns once with
    /// `FinalityUnavailable`, and the steady round retries it, backed
    /// off by the driver's shared pacer (P5-FX-017c-F1). While it is
    /// down, `cl_live` is false, the ChainLock height is unknown, and
    /// `Locked` events are ignored — Final comes from proof-of-work
    /// depth alone.
    ///
    /// Resumable: a failing REQUIRED phase is remembered and the next
    /// call retries from there (the caller loops until `Ok`). The one
    /// exception (P6-X113): a scan start (or re-check) below the stored
    /// headers is refused in the scan phase but fixed in the header phase,
    /// so the next call starts at the headers again — only a header pass
    /// extends the store down, and before `started` the startup's own is
    /// the only one there is. Headers, SML, sporks and ChainLock may
    /// therefore run more than once per startup: a repeated header pass
    /// follows forks and re-applies the tip like the first one, and the
    /// finality state is that of the latest run.
    /// `Event::Sync` transitions are emitted as phases change. With an
    /// empty watch set the scan and mempool phases are skipped (nothing
    /// to filter, nothing to observe) and a warning is emitted — a
    /// wallet without addresses has no unconfirmed txs to track.
    pub fn startup(&mut self, wallet: &impl WalletWatch) -> Result<(), CoreError> {
        // P6-X63b: a new startup has not tried the fast path yet (a
        // restart after an earlier attempt must not show its outcome).
        set_fast_restore_status(None);
        set_fast_restore_progress(0, 0);
        // P5-FX-011 (the owner's D8): a fresh process has an empty
        // rebroadcast registry — the ledger's unmined `OwnBroadcast`
        // rows are the persistent record of what is still owed. Reload
        // them before the first phase so the first steady round
        // rebroadcasts them (idempotent: already-tracked txids are
        // ignored; a wallet without a db simply has no rows).
        self.reload_own_unmined()?;
        // P6-X03 (finding 213): a fork rewind an earlier attempt could not
        // write comes first — no phase below may scan (and move the marker
        // forward) while it stands above the fork. P6-X15: or a growth
        // rollback (the same hold).
        if let Some(f) = self.pending_rewind {
            self.rewind_scanned_height(f)?;
        }
        // P6-X19: a growth floor an earlier attempt could not write.
        if let Some(f) = self.pending_growth_floor {
            self.note_growth_floor(f)?;
        }
        while !self.started {
            match self.next_phase {
                Phase::Headers => {
                    // Fable 016 (D3): before the header pass, tell the
                    // side the lowest height this wallet must cover —
                    // the pass extends the store down to the newest
                    // checkpoint at or below it (P5-FX-016a) when its
                    // base sits above. The scan's coverage gate below
                    // enforces the result: an uncovered start fails this
                    // startup and the driver retries the pass.
                    // P5-FX-016e (RESTORE-R F1): when the Electrum fast
                    // restore will run, the wallet only needs coverage
                    // down to the new-wallet base — the fast restore
                    // proves lower heights against the checkpoint roots
                    // (PLAN §5.11), so a full-history restore must not
                    // wait for the ~117 MB of P2P headers down to
                    // genesis before Electrum is even asked. Once the
                    // exchange has FAILED in this process the header
                    // pass itself must ask for the full 016b cover
                    // (`cover_height()`, the 016b behaviour), not keep
                    // asking for the base: the live side consumes the
                    // pending cover in its next header pass, so
                    // re-asking the base there would overwrite the
                    // gate's full-cover ask and the down-extension to
                    // genesis would never start (the gate alone asks
                    // AFTER its side has already run). Every other
                    // startup keeps `cover_height()` exactly as before.
                    let cover = if self.fast_restore_armed() && !self.fast_restore_failed {
                        self.new_wallet_base()
                    } else {
                        self.cover_height()
                    };
                    if let Some(cover) = cover {
                        self.side.cover_from(cover);
                    }
                    // P5-FX-020c (Fable 020 item 5): report the store's
                    // current position before the pass (0/0 on a fresh
                    // process; the stored tip after a restart) — the
                    // post-pass emission below carries the pass's result.
                    self.emit_sync(SyncPhase::Headers, self.tip.height, self.tip.height, None);
                    let h = self.side.headers().map_err(Self::map_side)?;
                    // P6-W13: the pass just fetched through the side's
                    // peers — publish its facts so the post-pass progress
                    // (and `PeersChanged`) carry the real count, not 0.
                    self.publish_peers_startup();
                    // P5-FX-020c (Fable 020 item 5): the pass's tip IS
                    // the quorum target — an agreed exit means the
                    // quorum agreed on exactly this tip, and a
                    // no-progress/budget exit stops at the best announced
                    // tip, which the side does not report separately
                    // through [`HeaderPhase`] (frozen contract). Across
                    // passes and restarts the emitted height rises
                    // toward it.
                    self.emit_sync(SyncPhase::Headers, h.tip, h.tip, None);
                    // P3-B4-10 (PLAN §5.10): reorg across restarts. The
                    // live side starts a fresh process with an EMPTY
                    // TipState, so it cannot notice an invalidated tip
                    // through a `Tip` event; it probed the connected
                    // peers instead and reports the fork it followed.
                    // Roll the ledger back to the fork BEFORE the tip
                    // arrives (mined rows above it return to Pending),
                    // and cap the persisted scan resume point so the
                    // invalidated range is re-scanned.
                    // P6-X27 (a4F F5, a4G F2): or a fork an earlier process
                    // followed and never booked (the side's note).
                    let followed = self.followed_fork()?;
                    if let Some(fork) = min_height(h.forked_at, followed) {
                        self.on_event(SpvEvent::Reorg { fork_height: fork })?;
                        // P6-X03 (finding 213): a failed rewind stops the
                        // startup here, before the Scan phase can write a
                        // marker above the fork; the retry carries it.
                        self.rewind_scanned_height(fork)?;
                        if followed.is_some() {
                            self.ack_followed_fork()?;
                        }
                        self.emit(Event::Warning(CoreWarning::Message(format!(
                            "reorg across restarts: the connected peers agreed our stored tip was invalidated; truncated to the fork at height {fork} and resynced"
                        ))));
                    }
                    // P3-H4 (Fable F16): an unagreed tip (a no-progress or
                    // pass-budget exit — on mainnet a handful of peers'
                    // tips, possibly one, was all we saw) must not advance
                    // Final by depth. Pass the ledger the
                    // `pow_verified_through` it already holds, not the new
                    // one: Confirmed rows stay Confirmed until an agreed
                    // tip carries the frontier past their 6th confirmation.
                    // Confirmed and ChainLock Final are otherwise
                    // unchanged (the ChainLock pin below still applies).
                    let pow_verified_through = if h.agreed {
                        h.pow_verified_through
                    } else {
                        let held = self
                            .ledger
                            .as_ref()
                            .map_or(0, |l| l.chain().pow_verified_through);
                        let unit = if h.peers == 1 { "peer" } else { "peers" };
                        self.emit(Event::Warning(CoreWarning::Message(format!(
                            "tip not confirmed by peer agreement ({n} {unit}); Final by depth paused",
                            n = h.peers
                        ))));
                        held
                    };
                    self.tip = TipState {
                        height: h.tip,
                        hash: h.hash,
                        pow_verified_through,
                        chainlocked_height: None,
                        agreed: h.agreed,
                    };
                    // P6-X113: a repeated header phase starts the finality
                    // chain over, so the live flag an earlier run set goes
                    // with its pin (the Chainlock phase sets both again).
                    self.cl_live = false;
                    // P4-B1-F7 decision 1: by the time `headers()` returns
                    // the side has stored the tip header — note its verified
                    // time (the same hash check as the `Tip` arm) BEFORE the
                    // ledger sees the tip. Without this only blocks carrying
                    // a wallet tx ever get a recorded time, so a wallet with
                    // no later activity never advances `effective_now` past
                    // its newest wallet-relevant block and a time-only
                    // future never unlocks — on mainnet too (F5E finding).
                    self.note_verified_header_time(h.tip, h.hash)?;
                    self.apply_ledger(&LedgerEvent::Tip {
                        height: h.tip,
                        pow_verified_through,
                        chainlocked_height: None,
                    })?;
                    // P4-A4-F1: fill the tip-ancestry window now that
                    // startup has set the tip — startup applies its tip
                    // through `apply_ledger` directly (never through the
                    // `Tip` arm), so without this the window stays empty
                    // and the first steady-round tip that must be placed
                    // by the walk (an extension) falls through to the
                    // store's base (a false reorg of the whole ledger).
                    // Best-effort: an unreadable store, or one that has
                    // not reached the tip, keeps the previous snapshot.
                    self.rebuild_tip_window();
                    self.next_phase = Phase::Sml;
                }
                Phase::Sml => {
                    // P5-FX-017b (Fable 017 D2): best effort — a failure
                    // skips the rest of the finality chain and goes
                    // straight to the scan; the steady round retries the
                    // chain, backed off by the driver's shared pacer
                    // (P5-FX-017c-F1).
                    self.publish_peers_startup();
                    match self.side.sml(self.tip.height) {
                        Ok(h) => {
                            self.sml_last = h;
                            self.next_phase = Phase::Sporks;
                        }
                        Err(e) => {
                            self.finality_failed("sml", &e);
                            self.next_phase = Phase::Scan;
                        }
                    }
                }
                Phase::Sporks => {
                    self.publish_peers_startup();
                    match self.side.sporks() {
                        Ok(()) => self.next_phase = Phase::Chainlock,
                        Err(e) => {
                            self.finality_failed("sporks", &e);
                            self.next_phase = Phase::Scan;
                        }
                    }
                }
                Phase::Chainlock => {
                    self.publish_peers_startup();
                    let cl = self.side.chainlock(self.tip.height);
                    match cl {
                        // P6-X113: a refused scan start runs this chain a
                        // second time; success ends an outage the first
                        // run left (the steady round would ignore `Locked`
                        // events and fetch the chain again).
                        Ok(cl) if self.finality_down => {
                            self.finality_recovered(cl)?;
                            self.next_phase = Phase::Scan;
                        }
                        Ok(cl) => {
                            self.tip.chainlocked_height = cl.chainlocked_height;
                            self.cl_live = cl.live;
                            // Refresh the ledger's chain context with the pin.
                            self.apply_ledger(&LedgerEvent::Tip {
                                height: self.tip.height,
                                pow_verified_through: self.tip.pow_verified_through,
                                chainlocked_height: cl.chainlocked_height,
                            })?;
                            // Publish the established tip to the snapshot cache and
                            // the stream (P3-B4-9): startup is the only place the
                            // tip is learned — the production side reports phases,
                            // not `SpvEvent::Tip` — and `Core::snapshot` /
                            // `sync --json` must report it. Without this,
                            // `snap.tip_*` stayed at its zero default for the whole
                            // run (the CLI printed "steady state at height 0").
                            self.emit(Event::Tip {
                                height: self.tip.height as u32,
                                hash: self.tip.hash,
                                chainlocked: cl.chainlocked_height == Some(self.tip.height),
                                agreed: self.tip.agreed,
                            });
                            self.next_phase = Phase::Scan;
                        }
                        Err(e) => {
                            self.finality_failed("chainlock", &e);
                            self.next_phase = Phase::Scan;
                        }
                    }
                }
                Phase::Scan => {
                    // P5-FX-020c (Fable 020 item 5): the pre-scan marker
                    // — nothing scanned this session yet (0), the target
                    // is the tip the header pass established. The resume
                    // point below corrects the height for a wallet that
                    // already covered the range before; the per-batch
                    // emissions carry the real progress from here on.
                    self.publish_peers_startup();
                    self.emit_sync(SyncPhase::Scanning, 0, self.tip.height, None);
                    let mut watch = wallet.watch().map_err(Self::map_side)?;
                    self.set_watch(watch.clone());
                    if watch.is_empty() {
                        self.emit(Event::Warning(CoreWarning::Message(
                            NO_WATCHED_ADDRESSES_WARNING.into(),
                        )));
                        // Still report steady state: the CLI poll decides
                        // exit on `SteadyState`, and a wallet-less `sync`
                        // must not time out (P3-B4-9).
                        self.emit_sync(
                            SyncPhase::SteadyState,
                            self.tip.height,
                            self.tip.height,
                            None,
                        );
                        self.next_phase = Phase::Steady;
                        self.started = true;
                        continue;
                    }
                    // P5-FX-004c (cancel-lane regression): the GUI's env-warm
                    // window (real header heights, P5-FX-020c) creates the
                    // wallet MID-SEQUENCE — this phase then adopts its watch
                    // set above while the runtime is still wallet-less
                    // (`ensure_spv` saw no wallet: `ledger` and `wallet_db`
                    // are `None`). Without attaching it HERE the adopted
                    // watch scans once but never persists its resume point
                    // (`persist_scanned_height` is a no-op without a
                    // `wallet_db`), and the steady-state pump (step 2) reads
                    // that same persisted point — with none it never scans
                    // past the startup tip, so a funded block mined while
                    // the sequence ran is never booked (rl-gui's
                    // `bootstrap_live_home_rows_and_price_off`). Attach now:
                    // the live Core's slot already carries the new wallet's
                    // db (`activate` sets `rt.db` at creation), so the scan
                    // persists its resume point and the pump continues
                    // from it. A standalone runtime has no live Core to
                    // attach from (`NotStarted`): keep today's behaviour.
                    if self.wallet_db.is_none() || self.ledger.is_none() {
                        match self.attach_appeared_wallet() {
                            Ok(()) => {}
                            Err(CoreError::NotStarted) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    // P6-X108: a first scan that never finished (an rc.1
                    // restore/import whose marker was set back below its
                    // own rows) has no saved flag — only an rc.2 restore
                    // writes it at file creation — so this open would read
                    // CatchUp, the "still scanning" note would not show
                    // and sends would not be refused. Backfill it before
                    // the first batch moves the marker; a present key is
                    // never touched.
                    self.backfill_first_scan_flag();
                    // P6-X123 (mainnet): known from here on, so no report of
                    // this start (a wallet at the tip, the re-check below)
                    // reads as done while a tail is unread. The freeze below
                    // is the range's own.
                    if self.hidden_list.is_some() {
                        let start = self.scan_start();
                        self.freeze_catchup(start);
                    }
                    // P6-X19: an earlier pass was cut (killed, paused, failed
                    // or capped) after a batch grew the gap window, so the
                    // blocks it had stored up to the resume point were never
                    // scanned with the addresses the growth added. Re-check
                    // them with the stored (grown) window BEFORE the scan
                    // goes on. The resume point stays where it is (the owner's
                    // P6-F011/F015 resume rule); a pause or another cut
                    // leaves the floor set for the next start.
                    let rechecked = self.recheck_grown_range(wallet)?;
                    if let Recheck::ScanFailed(e) = rechecked {
                        return Err(e);
                    }
                    // P6-X113: the refused start goes back to the header
                    // phase. Only a header pass extends the store, and the
                    // pump's rounds (the other ones) run after `started`.
                    // P6-X45b (X52a review C1): not while the scan is paused.
                    // Paused, the start finishes as it did before P6-X52a;
                    // the pump's first round holds the re-check, says
                    // "incomplete" and asks for the headers.
                    if let Recheck::Uncovered(from) = rechecked
                        && !rl_spv::scan::scanner::scan_paused()
                    {
                        self.side.cover_from(from);
                        let base = self.store_base().unwrap_or(0);
                        self.uncovered_below = Some(base);
                        self.publish_peers_startup();
                        self.next_phase = Phase::Headers;
                        return Err(CoreError::Other(format!(
                            "scan re-check start {from} is below the stored headers (base {base}): the store is being extended down first — history below {base} is not scanned yet"
                        )));
                    }
                    watch = self.watch.clone();
                    let start = self.scan_start();
                    // P5-FX-020c (Fable 020 item 5): a wallet that
                    // already covered `[.. start)` before this session
                    // starts with that height, not 0 — the resume point
                    // IS the scanned span.
                    self.emit_sync(
                        SyncPhase::Scanning,
                        start.saturating_sub(1),
                        self.tip.height,
                        None,
                    );
                    // P4-A1-3 (verified Electrum fast restore): a fresh
                    // wallet (no persisted `scanned_height`) asks an
                    // Electrum server for every watched scripthash's
                    // history and proves each entry against the headers
                    // we hold (or the checkpoint roots below the store's
                    // base, PLAN §5.11); each proven tx becomes the same
                    // `SpvEvent::ScanTx` a P2P scan would emit, and the
                    // resume point is the verified tip. Any unproven
                    // item, unreachable server or tip disagreement emits
                    // `ElectrumDisagreement` and the P2P scan below runs
                    // as 016b designed it — nothing Electrum said is kept.
                    // P5-FX-016e (RESTORE-R F1): the attempt runs BEFORE
                    // the coverage gate. The gate refuses a start below
                    // the store's base — for a fresh full-history
                    // restore that start is genesis, and a gate-first
                    // order forced the header pass to cover genesis
                    // (the ~117 MB of P2P headers) before the fast
                    // restore was even asked, although the fast restore
                    // proves those old heights against the checkpoint
                    // roots without them. One exchange per process: a
                    // failed attempt sets the flag and every later retry
                    // runs the P2P path directly (re-running the full
                    // exchange each round would delay the fallback by
                    // the whole deadline).
                    let fast = if self.fast_restore_armed() && !self.fast_restore_failed {
                        // P6-X63b: the first-scan screens show the step and,
                        // when no server answered, the P2P fallback line.
                        set_fast_restore_status(Some(FastRestoreStatus::Asking));
                        nudge_sync_progress();
                        let outcome = self.electrum_fast_restore(wallet, &watch, start);
                        // P6-X113: the app is closing (the exchange was cut
                        // for it): nothing failed, nothing is said.
                        if outcome.is_err() && rl_spv::scan::scanner::stop_requested() {
                            set_fast_restore_status(None);
                            return Err(CoreError::Other("scan stopped".into()));
                        }
                        set_fast_restore_status(Some(match &outcome {
                            Ok(_) => FastRestoreStatus::Done,
                            Err(FastRestoreError::Unreachable(_)) => FastRestoreStatus::Unreachable,
                            Err(_) => FastRestoreStatus::Failed,
                        }));
                        nudge_sync_progress();
                        match outcome {
                            Ok(r) => Some(r),
                            Err(e) => {
                                // The exchanges wrote their own lines.
                                if matches!(e, FastRestoreError::Unreachable(_)) {
                                    eprintln!("{}", e.log_line("any server"));
                                }
                                self.emit(Event::Warning(CoreWarning::ElectrumDisagreement(
                                    e.to_string(),
                                )));
                                self.fast_restore_failed = true;
                                None
                            }
                        }
                    } else {
                        None
                    };
                    // Fable 016 (D3): the coverage gate — a P2P scan
                    // never starts below what the header store covers.
                    // A successful fast restore skips the gate entirely:
                    // nothing below the store's base is scanned (the
                    // proven entries already cover it) and
                    // `uncovered_below` stays unset. An uncovered start
                    // (a restore older than the store's base) refuses to
                    // run and to persist `scanned_height`: it surfaces
                    // `uncovered_below` (the CLI line and the GUI pill
                    // then say "incomplete: history below N not scanned
                    // yet") and fails this startup — the driver retries,
                    // each time from the header phase (P6-X113), whose pass
                    // extends the store down (P5-FX-016a), until the start
                    // is covered. Before P6-X113 the retry resumed here: no
                    // header pass ran again and the store stayed where it
                    // was (measured 11-29). Nothing reports synced while
                    // it stands; the pre-Fable-016 behaviour clamped the
                    // start up and silently lost coins below the base. A
                    // resume PAST the tip (scanned_height == tip: the
                    // normal steady state) scans no blocks at all, so
                    // nothing below it can be uncovered — the gate only
                    // bites when the scan actually reads chain.
                    if fast.is_none() && start <= self.tip.height && !self.side.covers(start) {
                        // P5-FX-016e: the P2P fallback needs the
                        // restore's own cover. When armed, the header
                        // pass asked the side for the new-wallet base
                        // only, so ask for the full 016b cover now
                        // (birthday checkpoint / genesis). The retry's
                        // header phase asks for it too (the exchange has
                        // failed by then) and its pass extends the store.
                        if self.fast_restore_armed()
                            && let Some(cover) = self.cover_height()
                        {
                            self.side.cover_from(cover);
                        }
                        let base = self.store_base().unwrap_or(0);
                        self.uncovered_below = Some(base);
                        // P5-FX-020c (Fable 020 item 5): the gate's stuck
                        // position — nothing new is being scanned while
                        // the store extends down, so the resume point is
                        // the height, not the tip (the pre-gate tip/tip
                        // read as "done" to the pill).
                        self.publish_peers_startup();
                        self.emit_sync(
                            SyncPhase::Scanning,
                            start.saturating_sub(1),
                            self.tip.height,
                            None,
                        );
                        self.next_phase = Phase::Headers;
                        return Err(CoreError::Other(format!(
                            "scan start {start} is below the stored headers (base {base}): the store is being extended down first — history below {base} is not scanned yet"
                        )));
                    }
                    self.uncovered_below = None;
                    self.freeze_catchup(start);
                    // Spec 13 growth (P3-B4-7 item 4): a delivered ScanTx
                    // never marks its payee used, so the gap window can
                    // only grow by *observing* a payment to an own
                    // address. Mark every paid own address after each
                    // pass and rescan the same range while the wallet's
                    // watch set still grows.
                    let mut scanned = u64::MAX;
                    // The last pass's withheld list wins (a tx re-delivered
                    // on a growth rescan drops off; one withheld on every
                    // pass stays — that is the payment the peers keep
                    // withholding).
                    let mut withheld: Vec<(Hash256, u64)> = Vec::new();
                    // P5-FX-004a: set by the batched path's loop when a scan
                    // pause trips mid-scan; read by the shared tail to decide
                    // whether the phase ended paused (resume point left at
                    // the last finished batch) or clean. The fast-restore
                    // path never pauses (one exchange, no batches).
                    let mut paused = false;
                    let fast_done = fast.is_some();
                    if let Some((resume, final_watch, events, capped)) = fast {
                        // Fast restore succeeded: apply the proven
                        // events (its growth passes already marked the
                        // paid addresses and grew the watch set) and
                        // resume from the verified tip.
                        self.set_watch(final_watch);
                        if resume < self.tip.height {
                            // P4F-6-F1 decision 2: the accepted server
                            // lagged us by 1-2 blocks — its history has
                            // no entries above ITS tip. Keep the
                            // full-block catch-up for exactly that span
                            // (instead of clearing the range): a hidden
                            // payment in it is booked the moment its
                            // block lands, and a normal one is covered
                            // when the next session's scan resumes from
                            // `scanned_height` = the server's tip.
                            self.catchup_range = Some((resume, self.tip.height));
                            self.tail_checked = resume;
                        } else {
                            // P4-B1-F6: the server proved every watched
                            // scripthash's full history up to (or beyond)
                            // our tip — the full-block catch-up tail
                            // would only re-fetch it.
                            self.catchup_range = None;
                        }
                        // P4-B1-F11 decision 2: persist the tail key with
                        // the range — a lag span leaves its lowest height
                        // set; an equal-or-ahead restore clears it
                        // (nothing is left unchecked).
                        self.persist_catchup_unchecked();
                        self.persist_hidden_through(self.tip.height);
                        // P6-X69f (X93 review F1): the exchange stopped at its
                        // pass cap with addresses it never asked: the range is
                        // owed to them, before anything is booked (the tail's
                        // re-check scans it with the watch handed over below).
                        if capped {
                            self.note_growth_floor(start.saturating_sub(1))?;
                        }
                        // P6-A2g: one balance computation for the whole
                        // proven history (fable 022 item 2).
                        self.apply_scan_batch(&events)?;
                        // P6-X98 (X69f review C3): only now is it booked.
                        self.fast_restored = true;
                        // P6-X93 (X85 review P1): the P2P scan hands the
                        // side its watch with every batch; this path asked
                        // the side nothing, so its mempool phase and every
                        // round's scan ran with an empty watch (and skipped
                        // the wallet) until the app restarted. Hand over the
                        // stored watch: the proven window AND the coins just
                        // booked (their outpoints), as a scan pass ends.
                        let stored = wallet.watch().map_err(Self::map_side)?;
                        self.side.extend_watch(&stored).map_err(Self::map_side)?;
                        self.set_watch(stored);
                        scanned = resume;
                    } else {
                        // P6-X60: the pass slot clears however the loop ends.
                        let _pass_clear = ScanPassClear;
                        // P6-X98 (X69f review C4): a settled wallet that
                        // reopens with a gap is catching up.
                        set_scan_state(self.unsettled_state());
                        {
                            bump(|c| c.passes += 1);
                            // P6-X60: the last batch's progress waits for the
                            // pass decision (below).
                            let mut last_batch: Option<(u64, Option<u64>)> = None;
                            // P6-F011 (Fable 011, the owner, 11-18): set when a batch's
                            // `mark_paid` grew the window MID-PASS (step 1 handed the
                            // new elements to the running session). At the pass end
                            // the rescan then covers [start, growth point] once — even
                            // when the pass's final window read shows no further
                            // growth (option B: the rescan's coverage never shrinks).
                            // Per-pass: a pass that grows nothing must end at the
                            // fixed point, not carry its predecessor's flag on.
                            let mut grew_between_batches = false;
                            // P4-A6-2: the scan streams in height batches
                            // of at most 2,000 fully-scanned blocks. Each
                            // is applied and its resume point persisted
                            // before the next is asked for, so an
                            // interrupted restore resumes at the next
                            // batch — not the start of the range — with
                            // the rows it already booked (the ledger
                            // upserts by txid; a re-delivered tx never
                            // duplicates a row).
                            let mut cursor = start;
                            let mut batch: Vec<(Hash256, u64)> = Vec::new();
                            // P6-F015 (Fable 015): the lowest unresolved
                            // withheld height last resolved mid-pass.
                            // Re-resolving the same min would re-fetch
                            // the same full blocks every batch; a new
                            // min re-arms the trigger (an old low
                            // dropped, or a lower one appearing). The
                            // pass-end resolve retries whatever stayed
                            // unserved.
                            let mut last_resolved_min: Option<u64> = None;
                            // P5-FX-020c (Fable 020 item 5): per-batch sync
                            // progress — the pill sees scanned/target rise
                            // through the range instead of 0→100. The ETA
                            // needs two finished batches to have a rate
                            // (`None` before that); a growth rescan pass
                            // starts a fresh session (new local here).
                            let sync_started = Instant::now();
                            let mut sync_batches = 0u32;
                            loop {
                                // P5-FX-004a: batch boundary — a paused scan
                                // stops after the previous batch: the finished
                                // batches kept their persisted resume points,
                                // so the phase can end (steady state) and the
                                // scan resumes where it left off once the pause
                                // is lifted (`resume_scan`).
                                if rl_spv::scan::scanner::scan_paused() {
                                    paused = true;
                                    break;
                                }
                                let sc = match self.side.scan_batch(&watch, cursor) {
                                    Ok(sc) => sc,
                                    // The side's scanner saw the pause at its own
                                    // batch boundary — the same stop, from the
                                    // side's seat.
                                    Err(_e) if rl_spv::scan::scanner::scan_paused() => {
                                        paused = true;
                                        break;
                                    }
                                    Err(e) => {
                                        // P7-S8-7 (item 4): the error exit
                                        // sends the owed `BalanceChanged`
                                        // first (the last flushed batch may
                                        // have been throttled).
                                        let _ = self.settle_owed_balances();
                                        return Err(Self::map_side(e));
                                    }
                                };
                                bump(|c| c.batches += 1);
                                scanned = sc.scanned;
                                batch.extend(sc.withheld.iter().cloned());
                                // P5-A0-F3: persist the batch's paid-address
                                // rows BEFORE `on_event` books its ScanTx
                                // events. A restored wallet has no `addresses`
                                // row for a gap-window payee until
                                // `mark_paid` writes one, and `relevant_on`
                                // drops a coin that pays a row-less address —
                                // and every later scan starts at
                                // `scanned_height + 1`, so a row persisted
                                // after the batch's booking is never
                                // re-covered (the side dedups re-delivered
                                // txs). Marking first makes the first scan
                                // book pre-mined coins; `mark_paid` is
                                // idempotent, so the order changes nothing
                                // for a created wallet.
                                // P6-X19 (X19-R finding 3): a growing mark
                                // stores the pass's floor with its row.
                                let mut seen: Vec<Hash160> = Vec::new();
                                for ev in &sc.events {
                                    if let SpvEvent::ScanTx { tx, .. } = ev {
                                        for out in &tx.outputs {
                                            // P6-V41a (057 item 2): the set
                                            // beside `self.watch` (the local
                                            // `watch` is always its copy).
                                            // P6-AS7 (C6): asset scripts too.
                                            if let Some(h) = Self::payout_hash160(&out.script)
                                                && self.watch_members.contains(&h)
                                                && !seen.contains(&h)
                                            {
                                                seen.push(h);
                                            }
                                        }
                                    }
                                }
                                self.mark_payees(wallet, &seen, Some(start.saturating_sub(1)))?;
                                // P6-F011 (Fable 011, the owner, 11-18 — step 1):
                                // the batch's `mark_paid` may have grown the
                                // window. Hand the new elements to the running
                                // session so THIS pass's later batches already
                                // cover them — instead of rescanning the whole
                                // range once per 50-address widening (the old
                                // shape: a new pass per widening, error after
                                // eight). Option B: the rescan at the pass end
                                // below re-covers [start, growth point] once
                                // with the full window.
                                let grown_batch = wallet.watch().map_err(Self::map_side)?;
                                if watch_gained(&watch, &grown_batch) {
                                    // P6-X19: the batches of this pass stored
                                    // so far ran without the new elements, and
                                    // the re-cover waits for the pass end. Store
                                    // the pass's floor BEFORE this batch moves
                                    // the resume point: a pass cut from here on
                                    // is re-checked from the floor by the next
                                    // start. A failed write stops the scan.
                                    let floor = self.gain_floor(
                                        &watch,
                                        &grown_batch,
                                        start.saturating_sub(1),
                                    )?;
                                    self.note_growth_floor(floor)?;
                                    if let Err(e) = self.side.extend_watch(&grown_batch) {
                                        eprintln!(
                                            "spv: extend_watch rejected the grown watch mid-pass ({e}); \
                                             the rescan pass re-covers it"
                                        );
                                    }
                                    self.set_watch(grown_batch);
                                    watch = self.watch.clone();
                                    grew_between_batches = true;
                                }
                                // Persist the batch's resume point: the
                                // batch's highest fully-scanned height,
                                // capped below the lowest UNRESOLVED
                                // withheld height this pass has seen
                                // (P3-H7's cap — a withheld payment stays
                                // re-asked; P6-F015: the mid-pass
                                // resolution below drops the served false
                                // positives, so they stop capping).
                                let resume_of = |batch: &[(Hash256, u64)]| match batch
                                    .iter()
                                    .map(|(_, h)| *h)
                                    .min()
                                {
                                    Some(h) => sc.scanned.min(h.saturating_sub(1)),
                                    None => sc.scanned,
                                };
                                let resume = resume_of(&batch);
                                // P6-A2g: one balance computation per batch
                                // (fable 022 item 2) — the per-tx emissions
                                // ride the batch's close. P6-V41a (finding
                                // 057 item 3, 056 b): the batch's events
                                // and its resume point commit in ONE
                                // transaction — a crash mid-batch leaves
                                // neither, and the next scan resumes at
                                // the last committed point.
                                // P6-X69e (X69 review C3): a coin this batch
                                // books is a gain only the NEXT batch's watch
                                // read sees, after a network call. The floor
                                // goes to disk first, so a pause, a quit or a
                                // peer error in between leaves it.
                                let noted =
                                    self.note_new_coin(&sc.events, start.saturating_sub(1))?;
                                if let Err(e) =
                                    self.apply_scan_batch_with_marker(&sc.events, Some(resume))
                                {
                                    // P7-S8-7 (item 4): a failed batch send
                                    // the owed `BalanceChanged` first.
                                    let _ = self.settle_owed_balances();
                                    return Err(e);
                                }
                                // No gain after all (a coin spent within its
                                // own batch): the first note goes again.
                                let wallet_watch = match wallet.watch() {
                                    Ok(w) => w,
                                    Err(e) => {
                                        // P7-S8-7 (item 4): an error exit
                                        // sends the owed one first.
                                        let _ = self.settle_owed_balances();
                                        return Err(Self::map_side(e));
                                    }
                                };
                                if noted
                                    && !watch_gained(&watch, &wallet_watch)
                                    && let Err(e) = self.clear_growth_floor()
                                {
                                    let _ = self.settle_owed_balances();
                                    return Err(e);
                                }
                                // P6-F015 (Fable 015, the owner, 11-18): resolve
                                // the withheld entries the frontier has
                                // outrun — a false positive otherwise caps
                                // the resume point (below) for the whole
                                // pass, and a kill in between restarts the
                                // restore from the pin. A served false
                                // positive drops off; a genuine payment is
                                // booked and stays capped (F20); an unserved
                                // height keeps its cap (the safe default,
                                // retried by the pass-end resolve). Trigger
                                // only while the min is NEW: re-resolving an
                                // unchanged min would re-fetch the same
                                // blocks every batch.
                                if let Some(low) = batch.iter().map(|(_, h)| *h).min()
                                    && sc.scanned.saturating_sub(low) >= RESOLVE_GAP_BLOCKS
                                    && last_resolved_min != Some(low)
                                {
                                    last_resolved_min = Some(low);
                                    // P6-X19 (X19-R finding 2): a booked
                                    // payment that grows the window stores
                                    // the pass's floor at once — a pause or
                                    // a scan error before the next batch
                                    // would otherwise leave none.
                                    if let Err(e) = self.resolve_withheld(
                                        wallet,
                                        &mut batch,
                                        Some(start.saturating_sub(1)),
                                    ) {
                                        // P7-S8-7 (item 4): an error exit
                                        // sends the owed one first.
                                        let _ = self.settle_owed_balances();
                                        return Err(e);
                                    }
                                    // The resolution only drops entries
                                    // (a served false positive) or keeps
                                    // them — the point can only rise:
                                    // re-persist the raised one.
                                    let raised = resume_of(&batch);
                                    if raised != resume {
                                        self.persist_scanned_height(raised);
                                    }
                                }
                                // P5-FX-020c (Fable 020 item 5): this
                                // batch's progress — its highest
                                // fully-scanned height against the
                                // range's top.
                                sync_batches += 1;
                                let eta = (sync_batches >= 2).then(|| {
                                    Self::scan_eta(start, sc.scanned, self.tip.height, sync_started)
                                });
                                // P6-W13: the batch fetched through the
                                // side's peers — refresh their facts so
                                // this progress carries the live count
                                // (a peer may have joined or dropped).
                                self.publish_peers_startup();
                                if sc.done {
                                    // P6-X60: the range's top. Said only
                                    // once the pass decision below knows no
                                    // rescan follows: before, this line
                                    // ("Scanning 100 of 100") went out ahead
                                    // of a growth pass, the import screen
                                    // settled on it and Home read synced
                                    // while the rescan ran unseen.
                                    last_batch = Some((sc.scanned, eta));
                                    break;
                                }
                                // P6-X69f: never "Scanning tip of tip" from a
                                // batch that left something (a peer's cap).
                                if sc.scanned < self.tip.height {
                                    self.emit_sync(
                                        SyncPhase::Scanning,
                                        sc.scanned,
                                        self.tip.height,
                                        eta,
                                    );
                                }
                                cursor = sc.scanned + 1;
                            }
                            // P7-S8-7 (item 4): the pass ends (reached the
                            // top, or cut by a pause/stop/lock) — a cut
                            // pass's last batch may owe its balance. A
                            // pass that reached the top computes it in the
                            // last batch's own flush, so this is a no-op.
                            self.settle_owed_balances()?;
                            // A paused scan ends the phase at the last
                            // finished batch (its resume point is already
                            // persisted).
                            let grown = wallet.watch().map_err(Self::map_side)?;
                            if paused {
                                // P6-X69e (X69 review C3): the last batch's
                                // coins, which no batch's read has seen. The
                                // side gets them too: its mempool phase and
                                // its step 2 run with the set it was last
                                // handed, and a runtime set that already
                                // holds them would stop the next round's
                                // `recheck_grown_range` from handing them
                                // over.
                                if watch_gained(&watch, &grown) {
                                    let floor =
                                        self.gain_floor(&watch, &grown, start.saturating_sub(1))?;
                                    self.note_growth_floor(floor)?;
                                    self.side.extend_watch(&grown).map_err(Self::map_side)?;
                                    self.set_watch(grown);
                                }
                            } else {
                                withheld = batch;
                                // `grew_between_batches` covers the mid-pass
                                // growth step 1 already handed to the session
                                // (the final read then shows no further
                                // growth); the membership test (P6-X50)
                                // covers growth that slipped past it.
                                let grows = grew_between_batches || watch_gained(&watch, &grown);
                                eprintln!("scan: main pass done at {scanned}");
                                self.emit_pass_end(last_batch, grows, 0, start);
                                if grows {
                                    // P6-X69 (the owner, 11-27: "we only need
                                    // one initial scan"): the pass does NOT
                                    // run again and the marker does NOT go
                                    // back. The batches stored before a
                                    // growth ran with the narrower watch
                                    // (a new address, or a coin booked
                                    // after its spend went by), so the
                                    // range keeps its floor and the
                                    // re-check below covers it once, with
                                    // a cursor of its own. Before, the
                                    // marker went back to `start - 1` and
                                    // the whole range was scanned again as
                                    // a first scan, up to eight times, and
                                    // a quit in between started at the
                                    // range's first block.
                                    let floor =
                                        self.gain_floor(&watch, &grown, start.saturating_sub(1))?;
                                    self.note_growth_floor(floor)?;
                                }
                                self.set_watch(grown);
                            }
                        }
                    }
                    // P3-H7 (Fable F20): a payment the peers withheld is
                    // not forgotten — one warning per txid, and the
                    // persisted resume point caps BELOW the lowest
                    // withheld height. `scan_start` reads
                    // `scanned_height + 1`, so the next sync starts at or
                    // below the withheld range and re-asks it.
                    if paused {
                        // P5-FX-004a (Fable 004 item a, the owner's D5): the
                        // scan is PAUSED, not failed: leave the resume
                        // point at the last finished batch (every batch
                        // persisted its own point as it went) and go
                        // straight to the mempool phase — the driver keeps
                        // running (the pump owns the rounds) and the scan
                        // resumes from the persisted point once the pause
                        // is lifted. The withheld warnings defer to the
                        // next scan (the cap persists them either way).
                        // X15-R finding 1, the startup's side of it: a
                        // pause before ANY batch finished on a wallet with
                        // no marker yet (a restore's first batch) would
                        // leave none, and the side's scan step only runs
                        // from a stored marker. Store the range's floor.
                        // P6-X69f (X93 review F2): no batch handed the side
                        // the watch either, and with an empty one its rounds
                        // skip the wallet, also after Resume.
                        if scanned == u64::MAX {
                            self.side
                                .extend_watch(&self.watch)
                                .map_err(Self::map_side)?;
                            self.rollback_scanned_height(start.saturating_sub(1))?;
                        }
                    } else {
                        // P6-A2m: before the final cap, resolve the
                        // withheld list against the full blocks it names
                        // — a served false positive drops off (the resume
                        // point then reaches the scan's tip), a served
                        // payment is booked and stays capped, an
                        // unserved height keeps the cap (the safe
                        // default).
                        // P6-X19 (X19-R finding 2): this runs after the
                        // pass loop, so a growth here gets no rescan pass:
                        // it stores the floor, and the first pump round's
                        // re-check covers the range with the grown window.
                        self.resolve_withheld(
                            wallet,
                            &mut withheld,
                            Some(start.saturating_sub(1)),
                        )?;
                        // P3-H7 (Fable F20): a payment the peers withheld is
                        // not forgotten — one warning per txid, and the
                        // persisted resume point caps BELOW the lowest
                        // withheld height. `scan_start` reads
                        // `scanned_height + 1`, so the next sync starts at or
                        // below the withheld range and re-asks it.
                        if !withheld.is_empty() {
                            for (txid, height) in &withheld {
                                self.on_event(SpvEvent::ScanWarning {
                                    message: format!(
                                        "payment {txid} at height {height} was withheld by peers; it will be re-asked next sync"
                                    ),
                                })?;
                            }
                        }
                        let resume = match withheld.iter().map(|(_, h)| *h).min() {
                            Some(h) => h.saturating_sub(1),
                            None => scanned,
                        };
                        // Clean scan: persist the final resume point (on the
                        // batched path the last batch already wrote it — the
                        // write is idempotent; on the fast-restore path this
                        // is the only one). Best-effort.
                        self.persist_scanned_height(resume);
                        // P6-X69f (X93 review F3): a fast restore has no pass
                        // end to say it, and the mempool look comes before
                        // `SteadyState`. Not while the re-check below is owed.
                        if fast_done && matches!(self.growth_floor(), Ok(None)) {
                            self.emit_sync(SyncPhase::Scanning, resume, self.tip.height, None);
                        }
                        // P6-X69: the check the pass left owed (its floor),
                        // at once and in this phase. A cut leaves the floor
                        // and the cursor for the next start or round.
                        let rechecked = self.recheck_grown_range(wallet)?;
                        if let Recheck::ScanFailed(e) = rechecked {
                            return Err(e);
                        }
                        if rl_spv::scan::scanner::stop_requested() {
                            return Err(CoreError::Other("scan stopped".into()));
                        }
                    }
                    // P6-A2k (PLAN §4.6): the scan reached the tip with
                    // nothing withheld — hand the header space back: the
                    // side prunes its stored headers below the keep floor
                    // (the latest checkpoint − 60, the ChainLock pins, and
                    // the wallet's lowest confirming block). Best-effort:
                    // a failure only defers the prune to the next
                    // completed scan. Never mid-scan — the condition
                    // requires the phase's full completion.
                    // P6-X19: not while a growth floor stands (a capped
                    // pass): its re-check still needs the headers below.
                    // Review r1 C8: nor while the STORED marker is below
                    // the tip (the end-of-phase re-check lowers it for a
                    // height no endpoint served, and clears the floor): the
                    // next scan start still needs those headers. A runtime
                    // without a wallet db has no marker to ask.
                    let tip = self.tip.height;
                    let marker_at_tip =
                        self.wallet_db.is_none() || self.stored_marker().is_some_and(|m| m >= tip);
                    if !paused
                        && withheld.is_empty()
                        && scanned >= self.tip.height
                        && marker_at_tip
                        && matches!(self.growth_floor(), Ok(None))
                    {
                        // P6-X98 (X69f review C2): the prune drops the headers
                        // a birthday resolves against.
                        self.scan_covered = true;
                        // P6-X123: the full-block tail is proved against the
                        // headers below; the prune waits for it
                        // ([`Self::prune_after_pump_scan`]).
                        if self.tail_owed() {
                            self.prune_owed = true;
                        } else {
                            let floor = wallet.min_tx_height();
                            self.side.prune_after_scan(floor);
                        }
                    }
                    self.next_phase = Phase::Mempool;
                }
                Phase::Mempool => {
                    let mp = self.side.mempool().map_err(Self::map_side)?;
                    // P6-X69f (X93 review F4): the payees are marked first, as
                    // a round does: the ledger keeps a payment only for an
                    // address with a row. A mark that grew the window is
                    // settled here too.
                    let floor = self.stored_marker().unwrap_or(self.tip.height);
                    let mut paid = Vec::new();
                    for ev in mp.events {
                        self.apply_round_event(wallet, ev, &mut paid, Some(floor))?;
                    }
                    if !paid.is_empty()
                        && let Recheck::ScanFailed(e) = self.recheck_grown_range(wallet)?
                    {
                        return Err(e);
                    }
                    // P6-X80: a wallet attached in the Scan phase has had its
                    // mempool look now (its own sends were marked seen).
                    if !self.watch().is_empty() {
                        self.mempool_look_owed = false;
                    }
                    // P4F-5 decision 1: with Electrum on, every held
                    // asset id without a `Verified` row resolves here —
                    // after the scan and mempool phases, once per
                    // startup (each steady round re-runs it in pump).
                    self.resolve_held_assets();
                    // P6-X69: steady only when no re-check is owed (a
                    // marker a peer still caps reads as before here; the
                    // first round says where it stands).
                    self.recheck_ran = false;
                    self.emit_steady(0);
                    self.next_phase = Phase::Steady;
                    self.started = true;
                }
                Phase::Steady => return Ok(()),
            }
        }
        Ok(())
    }

    /// P5-FX-017b (Fable 017 D2): one best-effort finality phase
    /// (SML / sporks / ChainLock) failed. The outage state is set for
    /// the steady round's retry, and the warning is emitted exactly
    /// once per outage — never again until the chain recovers.
    fn finality_failed(&mut self, phase: &'static str, err: &SpvError) {
        // P5-FX-017c-F1: remember the failing phase and its user-safe
        // error for the steady retry's `SyncProgress` report (rule 8:
        // the same text the warning carries).
        self.finality_fail = Some((phase, err.to_string()));
        self.finality_down = true;
        if !self.finality_warned {
            self.finality_warned = true;
            self.emit(Event::Warning(CoreWarning::FinalityUnavailable {
                phase: phase.to_owned(),
                error: err.to_string(),
            }));
        }
    }

    /// P5-FX-017b: the whole best-effort finality chain succeeded — the
    /// steady round's retry recovered it. The pin and the live flag come
    /// back, the ledger's chain context is refreshed with the pin (the
    /// startup Chainlock phase does the same), the tip is republished,
    /// and the outage clears so a later failure warns again.
    fn finality_recovered(&mut self, cl: ClPhase) -> Result<(), CoreError> {
        // P5-FX-017c-F1: the chain recovered — reset the pacer's
        // "finality" backoff (a later outage starts at the 5 s base
        // again) and clear the retry report.
        if let Some(pacing) = &self.pacing {
            pacing
                .pacer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset(FINALITY_PACER_KEY);
            crate::driver::set_retry_report(None, None);
        }
        self.finality_fail = None;
        self.finality_down = false;
        self.finality_warned = false;
        self.tip.chainlocked_height = cl.chainlocked_height;
        self.cl_live = cl.live;
        self.apply_ledger(&LedgerEvent::Tip {
            height: self.tip.height,
            pow_verified_through: self.tip.pow_verified_through,
            chainlocked_height: cl.chainlocked_height,
        })?;
        self.emit(Event::Tip {
            height: self.tip.height as u32,
            hash: self.tip.hash,
            chainlocked: cl.chainlocked_height == Some(self.tip.height),
            agreed: self.tip.agreed,
        });
        Ok(())
    }

    /// P5-FX-017b (Fable 017 D2): one steady-round retry of the
    /// best-effort finality chain (SML → sporks → ChainLock) while it is
    /// down. A failed retry stays silent (the outage already warned); a
    /// full success recovers the pin. Only a ledger error on the
    /// recovery path propagates — a phase failure never fails the round.
    /// P5-FX-017c-F1: the pump runs this retry only when the driver's
    /// shared pacer says the `"finality"` phase is due; a failed retry
    /// records its backoff gap (5 s doubling to a 2 min ceiling, the
    /// startup's jitter) and reports the failing phase and the next
    /// retry in `SyncProgress`; [`Self::finality_recovered`] resets the
    /// pacer and clears the report.
    fn retry_finality(&mut self) -> Result<(), CoreError> {
        let tip = self.tip.height;
        let cl = match self.side.sml(tip) {
            Ok(h) => {
                self.sml_last = h;
                match self.side.sporks() {
                    Ok(()) => self.side.chainlock(tip),
                    Err(e) => {
                        self.finality_failed("sporks", &e);
                        self.report_finality_backoff();
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                self.finality_failed("sml", &e);
                self.report_finality_backoff();
                return Ok(());
            }
        };
        match cl {
            Ok(cl) => self.finality_recovered(cl),
            Err(e) => {
                self.finality_failed("chainlock", &e);
                self.report_finality_backoff();
                Ok(())
            }
        }
    }

    /// P5-FX-017c-F1: a steady finality retry failed — record the next
    /// backoff gap on the driver's shared pacer (the `"finality"` key:
    /// 5 s doubling to a 2 min ceiling, the startup's jitter) and
    /// publish the failing phase and its user-safe error plus the next
    /// retry in `SyncProgress`. Standalone runtimes (no pacing) keep
    /// the legacy silent retry.
    fn report_finality_backoff(&mut self) {
        let Some(pacing) = &self.pacing else {
            return;
        };
        let now = pacing.clock.now();
        let gap = pacing
            .pacer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_gap(FINALITY_PACER_KEY, now);
        let (phase, msg) = match self.finality_fail.take() {
            Some(f) => f,
            None => ("finality", String::new()),
        };
        crate::driver::set_retry_report(
            Some(format!("finality ({phase}): {msg}")),
            Some(gap.as_secs()),
        );
    }

    /// PLAN §5.4 scan start (P3-B4-7). Priority:
    /// 1. `scanned_height` + 1 — resume after the last clean scan;
    /// 2. the wallet's `birthday` — a restore/import's user-given or
    ///    derived value, or a created wallet's creation time minus the
    ///    two-hour TIMESTAMP_WINDOW (P6-A2n) — resolved to the highest
    ///    stored header with `time ≤ birthday`;
    /// 3. `scan_from` — written at wallet creation (newest checkpoint for
    ///    a created wallet, 1 for a restore);
    /// 4. neither key present → 1 (full scan).
    ///
    /// A runtime without a wallet db keeps the pre-P3-B4-7 fallback: the
    /// wallet's oldest mined tx height, clamped up to the newest embedded
    /// checkpoint.
    fn scan_start(&self) -> u64 {
        if let Some(db_path) = self.wallet_db.as_deref() {
            // P6-V41a: the three keys in one visit (the ledger's connection
            // when it is this file); a failed key read is unset, as before.
            let read = self.with_settings(db_path, |c| {
                let get = |key: &str| settings_get_on(c, key).ok().flatten();
                Ok([get("scanned_height"), get("birthday"), get("scan_from")])
            });
            match read {
                Ok([scanned, birthday, scan_from]) => {
                    let num = |v: Option<String>| v.and_then(|s| s.parse::<u64>().ok());
                    if let Some(h) = num(scanned) {
                        return h + 1;
                    }
                    return self.first_scan_start(num(birthday), num(scan_from));
                }
                Err(e) => {
                    eprintln!(
                        "spv: wallet db open for scan start failed ({e}); using the ledger fallback"
                    );
                }
            }
        }
        let cp = match self.chain {
            Chain::Mainnet => rl_spv::params::MAINNET.newest_checkpoint_height,
            Chain::Regtest => rl_spv::params::REGTEST.newest_checkpoint_height,
        };
        let oldest = self
            .ledger
            .as_ref()
            .and_then(|l| l.utxos().ok())
            .and_then(|rows| rows.iter().filter_map(|u| u.height).min());
        let start = match oldest {
            Some(h) => h.min(cp),
            None => cp,
        };
        start.max(1)
    }

    /// [`Self::scan_start`] with no resume point: the wallet's own scan
    /// start (its rules 2 to 4). A birthday resolves to the newest stored
    /// header with time ≤ birthday; a birthday older than everything cached
    /// (or no headers to resolve against) falls through to `scan_from`.
    fn first_scan_start(&self, birthday: Option<u64>, scan_from: Option<u64>) -> u64 {
        birthday
            .and_then(|b| self.birthday_height(b))
            .or(scan_from)
            .unwrap_or(1)
            .max(1)
    }

    /// Fable 016 (D3): the lowest height the header store must cover
    /// before a scan may start below it (PLAN §5.4), mirroring
    /// [`Self::scan_start`]'s priority:
    /// 1. the resume point (`scanned_height + 1`) — only the range from
    ///    where we resume needs covering;
    /// 2. a restore's `birthday` — the newest embedded checkpoint at or
    ///    below `B − 1 day` (one day of headroom before the earliest
    ///    possible spend), or genesis when the birthday predates the
    ///    table's first row;
    /// 3. `scan_from` — a created wallet's own table base (itself), or
    ///    genesis for a full-history restore (`scan_from = 1`);
    /// 4. no wallet db → `None` (nothing to cover; the scan is skipped
    ///    anyway). The side is told this before each header pass, which
    ///    extends the store down to the newest checkpoint at or below
    ///    it (P5-FX-016a); regtest resolves to genesis like the live
    ///    side's own cold base.
    fn cover_height(&self) -> Option<u64> {
        let db_path = self.wallet_db.as_deref()?;
        // P6-V41a: one visit, the ledger's connection when it is this file.
        let [scanned, birthday, scan_from, growth_floor, tail, through] = self
            .with_settings(db_path, |c| {
                let get = |key: &str| settings_get_on(c, key).ok().flatten();
                Ok([
                    get("scanned_height"),
                    get("birthday"),
                    get("scan_from"),
                    get(GROWTH_FLOOR_KEY),
                    get("catchup_unchecked_from"),
                    get(HIDDEN_THROUGH_KEY),
                ])
            })
            .ok()?;
        let num = |v: Option<String>| v.and_then(|s| s.parse::<u64>().ok());
        // 1. Resume: cover the resume point itself. P6-X19: or the growth
        //    floor below it, whose re-check reads the chain from there.
        if let Some(h) = num(scanned) {
            let from = match growth_floor.as_deref().and_then(parse_growth_floor) {
                Some(f) if f < h => f,
                _ => h,
            };
            // P6-X123: or an unread full-block tail, whose blocks are proved
            // against their stored headers.
            let from = match self.reads_hidden_list() {
                true => [num(tail).map(|t| t.saturating_sub(1)), num(through)]
                    .into_iter()
                    .flatten()
                    .fold(from, u64::min),
                false => from,
            };
            return Some(from + 1);
        }
        // 2. Birthday restore: the checkpoint at or below B − 1 day.
        //    P6-X34 (review C1): a birthday before the table's first row
        //    (the genesis time: the restore screen's oldest month, or a
        //    Core dump key stamped `nCreateTime = 1`) has no row at or
        //    below it. Its scan starts at 1, so it needs genesis: without
        //    a cover the store is never extended and the scan is held
        //    for good.
        if let Some(b) = num(birthday) {
            return rl_spv::live::checkpoint_at_or_below(self.chain, b.saturating_sub(86_400))
                .or(Some(0));
        }
        // 3. `scan_from`: a created wallet covers its own base; a
        //    full-history restore (`1`) covers genesis.
        match num(scan_from) {
            Some(f) if f > 1 => Some(f),
            _ => Some(0),
        }
    }

    /// P5-FX-016e (RESTORE-R F1): the base a created wallet scans from
    /// — the same height `create_wallet` writes into `scan_from`
    /// (`checkpoint_at_or_below(now − 1 day)`: the newest embedded
    /// checkpoint older than a day; regtest's created wallets cover
    /// genesis, matching their own table base). This is all the P2P
    /// header coverage a fresh restore needs while the Electrum fast
    /// restore runs: the fast restore proves lower heights against the
    /// checkpoint roots (PLAN §5.11), so asking the side for headers
    /// down to genesis for a full-history restore (`scan_from = 1`)
    /// would force the ~117 MB download the fast restore exists to
    /// avoid.
    fn new_wallet_base(&self) -> Option<u64> {
        match self.chain {
            Chain::Mainnet => {
                rl_spv::live::checkpoint_at_or_below(self.chain, unix_now().saturating_sub(86_400))
                    .or(Some(rl_spv::params::MAINNET.newest_checkpoint_height))
            }
            Chain::Regtest => Some(0),
        }
    }

    /// P5-FX-016e (RESTORE-R F1): whether this startup's scan takes
    /// the verified Electrum fast path — Electrum configured, no
    /// persisted resume point (a fresh restore). The header pass's
    /// cover ask and the scan phase both key off this predicate; a
    /// failed exchange sets [`Self::fast_restore_failed`] and the scan
    /// keeps its P2P fallback for the rest of the process.
    fn fast_restore_armed(&self) -> bool {
        self.electrum.is_some() && !self.has_scanned_height()
    }

    /// The header store's base height in the runtime's chain directory
    /// (`None` when there is no store yet) — Fable 016 (D3): the number
    /// reported as `uncovered_below` when a scan start sits below
    /// coverage ("history below N not scanned yet").
    fn store_base(&self) -> Option<u64> {
        let dir = self.chain_dir.as_deref()?;
        // P4F-15 (finding 031): the round's shared store — the read is
        // read-only and stays warm for the next reader.
        rl_spv::live::shared_store::SharedStore::for_dir(dir)
            .with_store(|store| Some(store.dat.base_height()))
            .ok()
            .flatten()
    }

    /// Fable F18 (P4-A4-2): walk `prev_block` down from the new tip
    /// through the header store until it meets the stored tip's ancestry
    /// (the `tip_window` snapshot taken when that tip was
    /// applied); the meeting point is the fork height.
    ///
    /// Returns `None` — the caller falls back to the height/hash
    /// heuristic — when there is no header store, the store has not
    /// reached the new tip (or holds a different tip), or the walk hits
    /// a broken link. An empty `tip_window` also returns `None`: without
    /// the snapshot the walk cannot distinguish a shared ancestry from a
    /// fork, so the heuristic applies (P4-A4-F1). Reaching the store's
    /// base record without a window match returns `Some(base)`: the base
    /// is the cold-start checkpoint anchor on every chain, so it IS in
    /// the stored tip's ancestry — a fork below the window floor then
    /// rolls back above the base (over-rollback, never under).
    fn ancestry_fork(&self, height: u64, hash: Hash256) -> Option<u64> {
        let dir = self.chain_dir.as_deref()?;
        // P4F-15 (finding 031): the round's shared store — the walk
        // reads it read-only, and it stays warm for the next reader.
        rl_spv::live::shared_store::SharedStore::for_dir(dir)
            .with_store(|store| {
                if store.dat.tip_height() != Some(height) {
                    return None;
                }
                let mut hdr = store.read_header(height)?;
                if hdr.hash() != hash {
                    return None;
                }
                let base = store.dat.base_height();
                // The window is contiguous and ascending: index a visited height
                // directly.
                let (window_floor, window_top) =
                    match (self.tip_window.first(), self.tip_window.last()) {
                        (Some(&(f, _)), Some(&(t, _))) => (f, t),
                        // P4-A4-F1: an empty window means the walk could not run —
                        // the snapshot was never built (startup applies its tip
                        // through `apply_ledger`, not the `Tip` arm). Return `None`
                        // so the caller falls back to the height/hash heuristic;
                        // reporting `Some(base)` here would cap the ledger at the
                        // store's base on the first tip after a restart — a false
                        // reorg of the whole ledger.
                        _ => return None,
                    };
                for h in (base..=height).rev() {
                    if window_floor <= h
                        && h <= window_top
                        && self.tip_window[(h - window_floor) as usize].1 == hdr.hash()
                    {
                        return Some(h);
                    }
                    if h == base {
                        // The base record is the shared checkpoint anchor — the
                        // walk meets the stored chain's ancestry here at the
                        // latest.
                        return Some(base);
                    }
                    let prev = store.read_header(h - 1)?;
                    if prev.hash() != hdr.prev_block {
                        return None; // broken link in the store — heuristic fallback
                    }
                    hdr = prev;
                }
                Some(base) // unreachable: the loop returns at h == base
            })
            .ok()
            .flatten()
    }

    /// Fable F18 (P4-A4-2): refresh `tip_window` — the last
    /// [`TIP_ANCESTRY_WINDOW`] `(height, hash)` pairs of the stored
    /// chain, read from the header store. Called after every applied
    /// [`SpvEvent::Tip`]: the next tip's ancestry walk needs this chain's
    /// hashes before the side's fork follow truncates them away.
    /// Best-effort: an unreadable store, an empty store, or one that has
    /// not reached (or has moved past) the applied tip keeps the
    /// previous snapshot.
    fn rebuild_tip_window(&mut self) {
        let Some(dir) = self.chain_dir.as_deref() else {
            return;
        };
        // P4F-15 (finding 031): the round's shared store — read-only
        // here, stays warm for the next reader.
        let _ = rl_spv::live::shared_store::SharedStore::for_dir(dir).with_store(|store| {
            let Some(tip) = store.dat.tip_height() else {
                return;
            };
            if tip != self.tip.height {
                return;
            }
            let base = store.dat.base_height();
            let from = tip
                .saturating_sub(TIP_ANCESTRY_WINDOW.saturating_sub(1))
                .max(base);
            let mut window = Vec::with_capacity((tip - from + 1) as usize);
            for h in from..=tip {
                match store.read_header(h) {
                    Some(hdr) => window.push((h, hdr.hash())),
                    None => return, // sparse store: keep the previous snapshot
                }
            }
            self.tip_window = window;
        });
    }

    /// P3-B4-10 (PLAN §5.10): after a reorg, cap the persisted scan resume
    /// point at the fork height. `scan_start` returns `scanned_height + 1`,
    /// so the cap makes the Scan phase resume at `fork + 1` and re-scan
    /// exactly the range the fork invalidated.
    ///
    /// P6-X03 (finding 213): NOT best-effort. A forward marker write that
    /// fails leaves an older, safe resume; a REWIND that fails leaves the
    /// marker above the fork, over blocks the fork replaced. A failed read
    /// or write is an error ([`CoreError::Io`]): the caller stops, and no
    /// marker moves forward until the rewind is on disk.
    ///
    /// P6-X15 (X15-R finding 1): `set_unset` is the growth rollback's
    /// difference. A fork leaves an UNSET marker unset (nothing was scanned,
    /// so nothing is invalidated). A growth rollback writes its floor then
    /// too: the live side's scan step only runs from a stored marker, so a
    /// wallet that appeared mid-run and lost its first rescan batch would
    /// otherwise not be scanned again in this run.
    ///
    /// P6-X19: `floor` is the stored growth floor, if any. Once the marker
    /// is at or below it (or unset) the floor has nothing left to re-check
    /// — the scan runs from the marker with the stored window anyway — so
    /// it is cleared in the SAME transaction as the marker's write. A floor
    /// still below the marker stays. Returns whether the floor was cleared.
    fn cap_scanned_height(
        &self,
        fork: u64,
        set_unset: bool,
        floor: Option<u64>,
    ) -> Result<bool, CoreError> {
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(false);
        };
        let in_tx = self.settings_in_batch_tx(path);
        match self.with_settings(path, |c| {
            let cur = settings_get_on(c, "scanned_height")?.and_then(|s| s.parse::<u64>().ok());
            let lower = cur.map_or(set_unset, |c| c > fork);
            let marker = if lower { Some(fork) } else { cur };
            let drop_floor = floor.is_some_and(|f| marker.is_none_or(|m| f >= m));
            // P6-X69: the re-check cursor goes with the floor, and never
            // stays above a lowered marker (the blocks above it are no
            // longer the ones it re-checked).
            let cursor = settings_get_on(c, RECHECK_CURSOR_KEY)?.filter(|s| !s.is_empty());
            let cursor_to = match &cursor {
                Some(_) if drop_floor => Some(String::new()),
                Some(cur) if lower && cur.parse::<u64>().is_ok_and(|v| v > fork) => {
                    Some(fork.to_string())
                }
                _ => None,
            };
            // Several writes: one transaction (unless one is open already).
            let writes =
                usize::from(lower) + usize::from(drop_floor) + usize::from(cursor_to.is_some());
            let own_tx = writes > 1 && c.is_autocommit();
            if own_tx {
                c.execute_batch("BEGIN IMMEDIATE")?;
            }
            let wrote = (|| -> rusqlite::Result<()> {
                if let Some(to) = &cursor_to {
                    settings_set_on(c, RECHECK_CURSOR_KEY, to)?;
                }
                if lower {
                    settings_set_on(c, "scanned_height", &fork.to_string())?;
                }
                if drop_floor {
                    settings_set_on(c, GROWTH_FLOOR_KEY, "")?;
                }
                Ok(())
            })();
            if own_tx {
                let ended = match &wrote {
                    Ok(()) => c.execute_batch("COMMIT"),
                    Err(_) => Ok(()),
                };
                if wrote.is_err() || ended.is_err() {
                    let _ = c.execute_batch("ROLLBACK");
                }
                ended?;
            }
            wrote.map(|()| (lower || drop_floor, drop_floor))
        }) {
            Ok((wrote, dropped)) => {
                if wrote && !in_tx {
                    bump(|c| c.txs_committed += 1);
                }
                Ok(dropped)
            }
            Err(e) => Err(CoreError::Io(format!(
                "spv: the scan resume point could not be moved back to height {fork} ({e}); the scan waits until it can"
            ))),
        }
    }

    /// P6-X03 (finding 213): [`Self::cap_scanned_height`] for a running
    /// round. A failed rewind is remembered in `pending_rewind` (the lowest
    /// fork wins), so the next round retries it before anything else.
    fn rewind_scanned_height(&mut self, fork: u64) -> Result<(), CoreError> {
        self.lower_scanned_height(fork, false)
    }

    /// P6-X15: a growth rollback (the gap window grew, the range goes back
    /// to its floor for the rescan) takes the fork rewind's path: held in
    /// `pending_rewind` when it fails, and once on disk the next round
    /// re-scans from it as from a fork. Unlike a fork rewind it also sets an
    /// UNSET marker (see [`Self::cap_scanned_height`]); `floor` is at most
    /// `scan_start() - 1`, so nothing unscanned is ever marked scanned.
    fn rollback_scanned_height(&mut self, floor: u64) -> Result<(), CoreError> {
        self.lower_scanned_height(floor, true)
    }

    /// The shared body. A held growth rollback keeps its "set an unset
    /// marker" through every retry, also one a fork rewind starts: the
    /// lower target of the two is written, which only scans more.
    fn lower_scanned_height(&mut self, to: u64, rollback: bool) -> Result<(), CoreError> {
        let to = self.pending_rewind.map_or(to, |p| p.min(to));
        let rollback = rollback || self.pending_rollback;
        // P6-X19: a growth floor the lowered marker reaches goes with it.
        // P6-X50: an unreadable floor holds the rewind like a failed write.
        let floor = match self.growth_floor() {
            Ok(floor) => floor,
            Err(e) => {
                self.pending_rewind = Some(to);
                self.pending_rollback = rollback;
                return Err(e);
            }
        };
        let done = self.cap_scanned_height(to, rollback, floor);
        self.pending_rewind = done.is_err().then_some(to);
        self.pending_rollback = done.is_err() && rollback;
        if matches!(done, Ok(true)) {
            self.growth_floor = Some(None);
        }
        done.map(|_| ())
    }

    /// P6-X27 (a4F F5, a4G F2): a fork the live side followed (its store
    /// dropped the replaced headers) that no runtime has booked yet — the
    /// side's [`rl_spv::live::FORK_FOLLOWED_SETTING`] note, written before
    /// the truncation. Read fresh every time (the side writes it); a value
    /// that does not parse reads as 0 (roll back more, never less). A read
    /// error fails closed.
    fn followed_fork(&self) -> Result<Option<u64>, CoreError> {
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(None);
        };
        self.with_settings(path, |c| {
            settings_get_on(c, rl_spv::live::FORK_FOLLOWED_SETTING)
        })
        .map(|v| v.as_deref().and_then(parse_growth_floor))
        .map_err(|e| CoreError::Io(format!("spv: reading the followed-fork note: {e}")))
    }

    /// Clear the note once its `Reorg` is booked and the marker is rewound
    /// to it (one thread runs the side and this runtime: nothing writes the
    /// note in between). A failed clear stops the round; the next one books
    /// the note again (a second `Reorg` changes no rows).
    fn ack_followed_fork(&self) -> Result<(), CoreError> {
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(());
        };
        self.write_setting(path, rl_spv::live::FORK_FOLLOWED_SETTING, "")
            .map_err(|e| CoreError::Io(format!("spv: clearing the followed-fork note: {e}")))
    }

    /// P6-X19: the stored growth floor (`scan_growth_floor`), read once per
    /// wallet db. `Some(f)`: a pass that started at `f + 1` grew the gap
    /// window after it had stored batches, and its range has not been
    /// re-covered with the grown window since. A read that fails is not
    /// remembered (the next call reads again) and, P6-X50 (a4 fix-check,
    /// GPT F6), is an error: an unreadable floor is never taken for "no
    /// floor" (the round stops before the marker moves and reads again).
    fn growth_floor(&mut self) -> Result<Option<u64>, CoreError> {
        if let Some(known) = self.growth_floor {
            return Ok(known);
        }
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(None);
        };
        let read = self
            .with_settings(path, |c| settings_get_on(c, GROWTH_FLOOR_KEY))
            .map_err(|e| {
                CoreError::Io(format!(
                    "spv: reading the re-check point for newly covered addresses failed ({e})"
                ))
            })?;
        let floor = read.as_deref().and_then(parse_growth_floor);
        self.growth_floor = Some(floor);
        Ok(floor)
    }

    /// P6-X19: store `floor` as the growth floor (the lower of it and a
    /// floor already stored). Called when a batch's `mark_paid` grew the
    /// window, BEFORE that batch moves the resume point. NOT best-effort: a
    /// failed write is an error ([`CoreError::Io`]) that stops the round,
    /// and `pending_growth_floor` holds the floor for the next round's
    /// first step — without it a cut pass would leave the marker over
    /// blocks the new addresses never saw, with nothing on disk to say so.
    fn note_growth_floor(&mut self, floor: u64) -> Result<(), CoreError> {
        let floor = self.pending_growth_floor.map_or(floor, |p| p.min(floor));
        let Some(path) = self.wallet_db.clone() else {
            return Ok(());
        };
        // P6-X69 (cursor rule 1): a growth, also one that keeps the floor's
        // value, owes the whole range again under the wider window. The
        // cursor is emptied BEFORE the floor is written: a cut between the
        // two leaves more to re-check, never less. A failed reset holds the
        // floor as pending, like a failed floor write.
        if let Err(e) = self.reset_recheck_cursor(&path) {
            self.pending_growth_floor = Some(floor);
            return Err(e);
        }
        if self.growth_floor.flatten().is_some_and(|f| f <= floor) {
            self.pending_growth_floor = None;
            return Ok(());
        }
        let in_tx = self.settings_in_batch_tx(&path);
        let wrote = self.with_settings(&path, |c| {
            let cur = settings_get_on(c, GROWTH_FLOOR_KEY)?
                .as_deref()
                .and_then(parse_growth_floor);
            let to = cur.map_or(floor, |c| c.min(floor));
            if cur != Some(to) {
                settings_set_on(c, GROWTH_FLOOR_KEY, &to.to_string())?;
            }
            Ok((to, cur != Some(to)))
        });
        match wrote {
            Ok((to, changed)) => {
                if changed && !in_tx {
                    bump(|c| c.txs_committed += 1);
                }
                self.growth_floor = Some(Some(to));
                self.pending_growth_floor = None;
                Ok(())
            }
            Err(e) => {
                self.pending_growth_floor = Some(floor);
                Err(CoreError::Io(format!(
                    "spv: the re-check point for newly covered addresses (height {floor}) could not be stored ({e}); the scan waits until it can"
                )))
            }
        }
    }

    /// P6-X69e (X69 review C4): the floor for a growth that widened the
    /// window (a new address), found by a pass whose own floor is `floor`.
    /// A first scan that was cut and resumed starts above the wallet's own
    /// scan start, and the blocks in between ran with the narrower window:
    /// they are owed the wider one too, so the floor is the wallet's.
    ///
    /// Only while that first scan is pending (P6-X77's saved flag). A
    /// settled wallet only adds new blocks: its rounds and its starts keep
    /// the pass's floor, or every payment to a fresh address would check
    /// the whole history again. And not once a Fast restore of this process
    /// proved the history, or its scan phase ended complete (P6-X98: the flag
    /// is still set in the mempool look that follows): no pass was cut. An
    /// unreadable setting is an error (the batch is not booked, the next round
    /// asks again).
    fn widened_floor(&self, floor: u64) -> Result<u64, CoreError> {
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(floor);
        };
        if self.fast_restored || self.scan_covered {
            return Ok(floor);
        }
        let [pending, birthday, scan_from] = self
            .with_settings(path, |c| {
                Ok([
                    settings_get_on(c, crate::send::FIRST_SCAN_PENDING_KEY)?,
                    settings_get_on(c, "birthday")?,
                    settings_get_on(c, "scan_from")?,
                ])
            })
            .map_err(|e| {
                CoreError::Io(format!("spv: reading the scan resume point failed ({e})"))
            })?;
        if pending.is_none_or(|v| v == "0") {
            return Ok(floor);
        }
        let num = |v: Option<String>| v.and_then(|s| s.parse::<u64>().ok());
        let own = self.first_scan_start(num(birthday), num(scan_from));
        Ok(floor.min(own.saturating_sub(1)))
    }

    /// P6-X69e (X69 review C4): the floor for the watch gain `have` to
    /// `now`: [`Self::widened_floor`] when it holds a new address, the
    /// pass's own `floor` for coins alone (their spends are not below it).
    fn gain_floor(&self, have: &WatchSet, now: &WatchSet, floor: u64) -> Result<u64, CoreError> {
        if watch_widened(have, now) {
            self.widened_floor(floor)
        } else {
            Ok(floor)
        }
    }

    /// P6-X69e (X69 review C3): does this batch pay a watched address a
    /// coin the ledger has no row for yet? Booking it is a watch gain. (An
    /// unreadable row counts as none: one re-check more, never less.)
    fn books_new_coin(&self, events: &[SpvEvent]) -> bool {
        let Some(ledger) = self.ledger.as_ref() else {
            return false;
        };
        let held = |txid: &Txid, vout: usize| {
            ledger
                .db()
                .conn()
                .prepare_cached("SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2")
                .and_then(|mut st| {
                    st.exists(rusqlite::params![txid.as_bytes().to_vec(), vout as i64])
                })
                .unwrap_or(false)
        };
        events.iter().any(|ev| {
            let SpvEvent::ScanTx {
                tx, txid: ev_txid, ..
            } = ev
            else {
                return false;
            };
            let mut txid = None;
            tx.outputs.iter().enumerate().any(|(vout, out)| {
                Self::payout_hash160(&out.script).is_some_and(|h| self.watch_members.contains(&h))
                    // P6-X162: seed the lazy id with the one carried by the
                    // event (computed once on the bytes as they arrived) —
                    // no re-hash.
                    && !held(txid.get_or_insert(*ev_txid), vout)
            })
        })
    }

    /// P6-X69e (X69 review C3): the growth floor before `events` are booked,
    /// when they carry a coin of the wallet's. True when no floor stood
    /// before.
    fn note_new_coin(&mut self, events: &[SpvEvent], floor: u64) -> Result<bool, CoreError> {
        if !self.books_new_coin(events) {
            return Ok(false);
        }
        let first = self.growth_floor()?.is_none();
        self.note_growth_floor(floor)?;
        Ok(first)
    }

    /// P6-X69: the stored re-check cursor (see [`RECHECK_CURSOR_KEY`]).
    /// Unset, empty or unparsable reads as `None` (at the floor: re-check
    /// more, never less). A read error is an error.
    fn recheck_cursor(&self) -> Result<Option<u64>, CoreError> {
        let Some(path) = self.wallet_db.as_deref() else {
            return Ok(None);
        };
        self.with_settings(path, |c| settings_get_on(c, RECHECK_CURSOR_KEY))
            .map(|v| v.and_then(|s| s.parse::<u64>().ok()))
            .map_err(|e| {
                CoreError::Io(format!(
                    "spv: reading the re-check progress for newly covered addresses failed ({e})"
                ))
            })
    }

    /// P6-X69 (cursor rule 1): empty the re-check cursor. One read when it
    /// is already empty.
    fn reset_recheck_cursor(&self, path: &Path) -> Result<(), CoreError> {
        let in_tx = self.settings_in_batch_tx(path);
        let wrote = self.with_settings(path, |c| {
            let set = settings_get_on(c, RECHECK_CURSOR_KEY)?.is_some_and(|s| !s.is_empty());
            if set {
                settings_set_on(c, RECHECK_CURSOR_KEY, "")?;
            }
            Ok(set)
        });
        match wrote {
            Ok(set) => {
                if set && !in_tx {
                    bump(|c| c.txs_committed += 1);
                }
                Ok(())
            }
            Err(e) => Err(CoreError::Io(format!(
                "spv: the re-check progress for newly covered addresses could not be reset ({e}); the scan waits until it can"
            ))),
        }
    }

    /// P6-X19 (X19-R findings 1-3): mark a scan's payees paid — every
    /// scan-path `mark_paid` outside the re-check goes through here, with
    /// `floor` = `start - 1` of the range the payees were found in (`None`:
    /// plain marks). A mark that grows the gap window stores the floor in
    /// its own transaction ([`WalletWatch::mark_paid_floored`]). After the
    /// marks — also when one failed part-way — a wallet watch wider than
    /// this runtime's (a wallet without the one-transaction mark, or growth
    /// it did not floor) stores the floor too, before anything is booked or
    /// a marker moves. The growth rollback clears it as before; a cut in
    /// between leaves it for the next re-check.
    fn mark_payees(
        &mut self,
        wallet: &impl WalletWatch,
        payees: &[Hash160],
        floor: Option<u64>,
    ) -> Result<(), CoreError> {
        if payees.is_empty() {
            return Ok(());
        }
        let Some(floor) = floor else {
            for h in payees {
                wallet.mark_paid(h).map_err(Self::map_side)?;
            }
            return Ok(());
        };
        // P6-X69e (X69 review C4): a mark that stores the floor widened the
        // STORED window, so it stores the widened floor. (The own one is put
        // back below when this runtime's window did not widen.)
        let wide = self.widened_floor(floor)?;
        let own = match wide < floor {
            true => Some(self.growth_floor()?.map_or(floor, |f| f.min(floor))),
            false => None,
        };
        let mut stored = false;
        let mut marked = Ok(());
        for h in payees {
            match wallet.mark_paid_floored(h, wide) {
                Ok(true) => {
                    // Committed with the row: keep the cache in step.
                    stored = true;
                    if self.wallet_db.is_some()
                        && let Some(cached) = self.growth_floor
                    {
                        self.growth_floor = Some(Some(cached.map_or(wide, |c| c.min(wide))));
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    marked = Err(Self::map_side(e));
                    break;
                }
            }
        }
        // The wallet's watch grew past the runtime's (a mark that failed
        // part-way, or one that stored no floor of its own; an unreadable
        // watch may have grown): store the floor here, fail closed.
        let grew = match wallet.watch() {
            Ok(w) if !watch_widened(&self.watch, &w) => {
                // The first index of a side: the stored window's seed moves
                // (0 to 1), the gap window (0 + 50) does not.
                if let Some(own) = own.filter(|_| stored) {
                    self.put_growth_floor(own)?;
                }
                watch_gained(&self.watch, &w).then_some(floor)
            }
            _ => Some(wide),
        };
        if let Some(floor) = grew {
            // The floor's own error (`CoreError::Io`, held as pending) wins
            // when both fail.
            let noted = self.note_growth_floor(floor);
            return noted.and(marked);
        }
        marked
    }

    /// P6-X19 (X19-R): the growth floor of a steady round's range, one
    /// below the start of the range its growth rescan re-covers: the
    /// round's scan start, widened down to a fork point (`fork + 1`).
    /// `None` without a round start (an empty watch pays nothing).
    fn round_floor(round_start: Option<u64>, fork: Option<u64>) -> Option<u64> {
        round_start.map(|r| {
            fork.map_or(r, |f| r.min(f.saturating_add(1)))
                .saturating_sub(1)
        })
    }

    /// P6-X69e: store `floor` as the growth floor, also above the stored
    /// one ([`Self::note_growth_floor`] only lowers it). A failed write
    /// leaves the lower one: more to re-check, never less.
    fn put_growth_floor(&mut self, floor: u64) -> Result<(), CoreError> {
        let Some(path) = self.wallet_db.clone() else {
            return Ok(());
        };
        let in_tx = self.settings_in_batch_tx(&path);
        self.with_settings(&path, |c| {
            settings_set_on(c, GROWTH_FLOOR_KEY, &floor.to_string())
        })
        .map_err(|e| {
            CoreError::Io(format!(
                "spv: the re-check point for newly covered addresses could not be stored ({e})"
            ))
        })?;
        if !in_tx {
            bump(|c| c.txs_committed += 1);
        }
        self.growth_floor = Some(Some(floor));
        Ok(())
    }

    /// P6-X19: clear the stored growth floor (an empty value, like
    /// `catchup_unchecked_from`). A no-op when none is set.
    fn clear_growth_floor(&mut self) -> Result<(), CoreError> {
        if self.growth_floor()?.is_none() {
            return Ok(());
        }
        let Some(path) = self.wallet_db.clone() else {
            return Ok(());
        };
        // P6-X69 (cursor rule 3): the cursor goes in the same transaction.
        let in_tx = self.settings_in_batch_tx(&path);
        self.with_settings(&path, |c| {
            let cursor = settings_get_on(c, RECHECK_CURSOR_KEY)?.is_some_and(|s| !s.is_empty());
            let own_tx = cursor && c.is_autocommit();
            if own_tx {
                c.execute_batch("BEGIN IMMEDIATE")?;
            }
            let wrote = (|| -> rusqlite::Result<()> {
                if cursor {
                    settings_set_on(c, RECHECK_CURSOR_KEY, "")?;
                }
                settings_set_on(c, GROWTH_FLOOR_KEY, "")
            })();
            if own_tx {
                let ended = match &wrote {
                    Ok(()) => c.execute_batch("COMMIT"),
                    Err(_) => Ok(()),
                };
                if wrote.is_err() || ended.is_err() {
                    let _ = c.execute_batch("ROLLBACK");
                }
                ended?;
            }
            wrote
        })
        .map_err(|e| {
            CoreError::Io(format!(
                "spv: the re-check point for newly covered addresses could not be cleared ({e})"
            ))
        })?;
        if !in_tx {
            bump(|c| c.txs_committed += 1);
        }
        self.growth_floor = Some(None);
        Ok(())
    }

    /// P6-X19: a pass over `[start ..= tip]` ended at its fixed point (no
    /// growth, every batch stored with the final window): a floor at or
    /// above `start - 1` is settled. A lower one (an unfinished re-check)
    /// stays.
    fn settle_growth_floor(&mut self, start: u64) -> Result<(), CoreError> {
        match self.growth_floor()? {
            Some(f) if f.saturating_add(1) >= start => self.clear_growth_floor(),
            _ => Ok(()),
        }
    }

    /// P6-X19: the range a set growth floor still owes, as `(floor, from,
    /// to)`. P6-X69: `from` is one past the re-check cursor (or the floor
    /// when no batch of an earlier re-check was stored), `to` the marker. A
    /// floor without a marker (nothing is recorded as scanned: the scan
    /// starts at the wallet's own floor), or one whose floor or cursor has
    /// reached the marker (a rewind took the marker down to it; the cursor
    /// rules keep "at the cursor" meaning "re-checked with the current
    /// window") owes nothing and is cleared.
    fn growth_recheck_range(&mut self) -> Result<Option<(u64, u64, u64)>, CoreError> {
        let Some(floor) = self.growth_floor()? else {
            return Ok(None);
        };
        let Some(path) = self.wallet_db.clone() else {
            return Ok(None);
        };
        let marker = self
            .with_settings(&path, |c| settings_get_on(c, "scanned_height"))
            .map_err(|e| CoreError::Io(format!("spv: reading the scan resume point failed ({e})")))?
            .and_then(|s| s.parse::<u64>().ok());
        let through = self.recheck_cursor()?.map_or(floor, |c| c.max(floor));
        match marker {
            Some(m) if through < m => Ok(Some((floor, through.saturating_add(1), m))),
            _ => {
                self.clear_growth_floor()?;
                Ok(None)
            }
        }
    }

    /// P6-X19: re-check the range a growth floor owes with the CURRENT
    /// (grown) window: the batch loop over `[floor + 1 ..= marker]`, payees
    /// marked and events booked, the marker NOT moved (the resume point
    /// keeps its progress — the owner's P6-F011/F015 rule). The floor is
    /// cleared only after a pass that grew nothing more; a pause, an error
    /// or a process death leaves it set, and the next start or round goes
    /// on with the re-check (the ledger upserts by txid — nothing is booked
    /// twice). A batch may reach past the marker; what it books there the
    /// scan from the marker simply finds booked.
    ///
    /// P6-X69: this is the ONE growth mechanism. A scan pass that ends
    /// with a grown watch (a new address, or a coin it booked) no longer
    /// rolls the marker back and scans again; it leaves its floor and comes
    /// here in the same phase or round. The re-check keeps a cursor
    /// ([`RECHECK_CURSOR_KEY`]), so an interrupted one resumes instead of
    /// starting at the floor again.
    fn recheck_grown_range(&mut self, wallet: &impl WalletWatch) -> Result<Recheck, CoreError> {
        // X19-R: a round cut after a mark grew the window leaves this
        // runtime's watch (and the side's) narrower than the stored one.
        // Adopt the stored window now, also while the re-check waits: the
        // side's scan step and a fork rescan from a rewind that drops the
        // floor (`cap_scanned_height`) then run with it, as that drop
        // assumes. An appeared wallet (empty watch) has its own path.
        // P6-X50 (a4 fix-check, GPT F1): BEFORE the range is read — a floor
        // at or above the marker (the mark's round was cut before any batch
        // moved the marker) is cleared there and owes no replay, but the
        // scan that goes on from the marker still needs the wider window.
        if self.growth_floor()?.is_some() && !self.watch.is_empty() {
            let stored = wallet.watch().map_err(Self::map_side)?;
            if watch_gained(&self.watch, &stored) {
                self.side.extend_watch(&stored).map_err(Self::map_side)?;
                self.set_watch(stored);
            }
        }
        let Some((floor, from, to)) = self.growth_recheck_range()? else {
            return Ok(Recheck::Done);
        };
        if self.watch.is_empty() {
            return Ok(Recheck::Held);
        }
        // P6-X52a (X34 review L-C2): coverage BEFORE the pause. A paused
        // re-check whose floor sits below the stored headers is still
        // incomplete history: answering `Held` first let the round's gate
        // drop `uncovered_below` while the pause lasted.
        if !self.side.covers(from) {
            return Ok(Recheck::Uncovered(from));
        }
        if rl_spv::scan::scanner::scan_paused() {
            // P6-X45b (X52a review C2; the owner, 11-26 17:46, "don't report
            // synced until it is synced"): covered, but the re-check has
            // not run. The round keeps a standing "incomplete" state until
            // it has (after Resume), see `Recheck::Paused`.
            return Ok(Recheck::Paused);
        }
        // P6-X69: the app is closing; the floor and the cursor stay.
        if rl_spv::scan::scanner::stop_requested() {
            return Ok(Recheck::Held);
        }
        if from > floor.saturating_add(1) {
            eprintln!("scan: check resumed at {from}");
        } else {
            eprintln!(
                "scan: checking for spent coins {from}..{to} ({} coins, {} in the filters)",
                self.watch.outpoints.len(),
                self.watch
                    .outpoints
                    .len()
                    .saturating_sub(self.watch.keyed.len())
            );
        }
        set_scan_state(ScanState::Recheck);
        // P6-X60's "pass 2" line: the re-check is that second pass.
        let _pass_clear = ScanPassClear;
        set_scan_pass(Some(1));
        set_sync_step(Some(
            "checking earlier blocks for newly covered addresses".to_owned(),
        ));
        self.recheck_ran = true;
        self.emit_sync(
            SyncPhase::Scanning,
            from.saturating_sub(1),
            self.tip.height.max(to),
            None,
        );
        let done = self.recheck_passes(wallet, floor, from, to);
        set_sync_step(None);
        nudge_sync_progress();
        done
    }

    /// P6-X34: the steady round's coverage gate (the startup scan's gate,
    /// Fable 016 D3, for [`Self::pump`]). `true` when a scan from `start`
    /// would read chain the header store does not hold: the side is asked
    /// for the wallet's cover (its next header pass extends the store
    /// down), `uncovered_below` carries the store's base to the pill and
    /// the CLI line ("incomplete: history below N not scanned yet" —
    /// nothing reports synced), and the caller must not scan. A start at
    /// or above the store's base is never held. A start past the tip is
    /// let through only when there is no store to ask (a standalone
    /// runtime): with a known base, a start below it is held even when it
    /// is past the tip (P6-X52a, see [`Self::hold_uncovered_under`]).
    fn hold_uncovered(&mut self, start: u64) -> bool {
        self.hold_uncovered_under(start, self.tip.height.max(self.uncovered_top))
    }

    /// [`Self::hold_uncovered`] against an explicit chain top. The fork
    /// rescan passes the round's tip from before its `Reorg`: that event
    /// lowers `self.tip` to the fork (down to 0 for a followed-fork note
    /// that does not parse), and a start measured against the lowered tip
    /// would read as "past the tip, nothing to scan" and never be held.
    ///
    /// P6-X52a (X34 reviews L-C3 / A-C1, A-C4): the hold is for a start
    /// BELOW the store's base only. `covers` is also false above the
    /// store's last record (a fork follow cut the store and the new
    /// branch is not stored yet): such a start reads no chain below the
    /// base and is not held. And with a known base, "past the tip" no
    /// longer lets a start below the base through: a corrupt followed-fork
    /// note lowers the tip to 0, and when its rewind is written a round
    /// late no remembered top is left to measure against.
    fn hold_uncovered_under(&mut self, start: u64, top: u64) -> bool {
        if self.side.covers(start) {
            return false;
        }
        match self.store_base() {
            Some(base) if start >= base => return false,
            Some(_) => {}
            // No store to ask (a standalone runtime): the side's answer
            // and the chain top decide, as before.
            None if start > top => return false,
            None => {}
        }
        // The round's refresh above the header pass (P6-F012) asks the
        // cover when the wallet was already attached; a wallet that
        // appeared in this round is asked for here — once per round.
        if let Some(cover) = self.cover_height()
            && self.round_cover != Some(cover)
        {
            self.side.cover_from(cover);
            self.round_cover = Some(cover);
        }
        let base = self.store_base().unwrap_or(0);
        if self.uncovered_below != Some(base) {
            eprintln!(
                "spv: scan start {start} is below the stored headers (base {base}): the \
                 store is being extended down first — history below {base} is not scanned yet"
            );
        }
        self.uncovered_below = Some(base);
        self.pump_uncovered = true;
        // P6-X45b (X52b review C2): the hold itself owes the header prune
        // (see `prune_after_pump_scan`). A hold taken and released within
        // one round (the side's header pass extends the store before its
        // scan step) is never seen at a round's top or end.
        self.prune_owed = true;
        self.uncovered_top = self.uncovered_top.max(top);
        let scanned = start.saturating_sub(1);
        self.emit_sync(SyncPhase::Scanning, scanned, top.max(scanned), None);
        true
    }

    /// The passes of [`Self::recheck_grown_range`]. The first pass starts
    /// at `from` (the cursor's resume point); a pass after a growth starts
    /// at `floor + 1` again.
    ///
    /// P6-X69, the cursor: a batch stores, in its own transaction, the end
    /// of the batch BEFORE it. One batch behind on purpose: a coin a batch
    /// books is a watch gain that only the next batch's window read can
    /// see, and that gain must reset the cursor before the cursor covers
    /// the coin's own block. The last batch of a pass stores none: the
    /// pass's end clears the floor and the cursor together. The cursor
    /// never passes a withheld entry this pass has not settled.
    fn recheck_passes(
        &mut self,
        wallet: &impl WalletWatch,
        mut floor: u64,
        from: u64,
        to: u64,
    ) -> Result<Recheck, CoreError> {
        let stopping =
            || rl_spv::scan::scanner::scan_paused() || rl_spv::scan::scanner::stop_requested();
        let mut watch = self.watch.clone();
        let mut first = from;
        for _pass in 0..SCAN_GROWTH_MAX_PASSES {
            bump(|c| c.passes += 1);
            // A payment this pass found may grow the window again (two
            // growths in one cut pass, or a chain of them): the range is
            // then covered once more, until a pass grows nothing.
            let mut grew = false;
            let mut cursor = first;
            let mut withheld: Vec<(Hash256, u64)> = Vec::new();
            // The previous batch's end, to store with this batch.
            let mut behind: Option<u64> = None;
            // Review r1 C1: the lowest withheld height the mid-pass
            // resolve last ran for (one fetch per stuck minimum).
            let mut last_resolved_min: Option<u64> = None;
            loop {
                if stopping() {
                    // P7-S8-7 (item 4): a stop sends the owed
                    // `BalanceChanged` first.
                    let _ = self.settle_owed_balances();
                    return Ok(Recheck::Held);
                }
                let sc = match self.side.scan_batch(&watch, cursor) {
                    Ok(sc) => sc,
                    Err(_e) if stopping() => {
                        let _ = self.settle_owed_balances();
                        return Ok(Recheck::Held);
                    }
                    Err(e) => {
                        let _ = self.settle_owed_balances();
                        return Ok(Recheck::ScanFailed(Self::map_side(e)));
                    }
                };
                bump(|c| c.batches += 1);
                // P5-A0-F3's order: the payee rows before the booking.
                // P6-X69: through `mark_payees` with the re-check's own
                // floor, so a mark that grows the window empties the cursor
                // in the mark's transaction (cursor rule 1).
                let mut paid: Vec<Hash160> = Vec::new();
                for ev in &sc.events {
                    self.collect_paid(ev, &mut paid);
                }
                if let Err(e) = self.mark_payees(wallet, &paid, Some(floor)) {
                    // P7-S8-7 (item 4): an error exit sends the owed one
                    // first.
                    let _ = self.settle_owed_balances();
                    return Err(e);
                }
                let grown = match wallet.watch() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = self.settle_owed_balances();
                        return Err(Self::map_side(e));
                    }
                };
                if watch_gained(&watch, &grown) {
                    // Cursor rules 1 and 2: any gain (a new address, or a
                    // coin the batch before booked) owes the range again.
                    if let Err(e) = self.note_growth_floor(floor) {
                        let _ = self.settle_owed_balances();
                        return Err(e);
                    }
                    if let Err(e) = self.side.extend_watch(&grown) {
                        eprintln!(
                            "spv: extend_watch rejected the grown watch mid-re-check ({e}); \
                             the next pass re-covers it"
                        );
                    }
                    self.set_watch(grown);
                    watch = self.watch.clone();
                    grew = true;
                }
                withheld.extend(sc.withheld.iter().filter(|(_, h)| *h <= to).cloned());
                // P6-X69e (X64a review F2): at the range's end the later
                // passes of the session deliver, from any height in it, and
                // the "one batch behind" cursor no longer stays below a
                // coin they book. So such a coin empties the cursor before
                // it is booked, and no cursor reaches `to` (that would read
                // as a finished re-check).
                let at_end = sc.scanned >= to;
                let late_coin = at_end && self.books_new_coin(&sc.events);
                if late_coin && let Err(e) = self.note_growth_floor(floor) {
                    // P7-S8-7 (item 4): an error exit sends the owed
                    // one first.
                    let _ = self.settle_owed_balances();
                    return Err(e);
                }
                // No marker: the resume point stays where the cut pass
                // left it. The cursor only in a pass that has not grown.
                let store = behind.filter(|b| !grew && !late_coin && *b < to);
                if let Err(e) = self.apply_scan_batch_with(&sc.events, None, store) {
                    // P7-S8-7 (item 4): a failed batch sends the owed
                    // `BalanceChanged` first.
                    let _ = self.settle_owed_balances();
                    return Err(e);
                }
                // Review r1 C1: the appear scan's mid-pass resolve, here
                // too. Without it one withheld false positive early in the
                // range kept the cursor below its height for the whole
                // pass, and a cut re-check started again near the floor.
                // A payment it books is a gain the next batch's watch read
                // sees (and its floor write empties the cursor), so that
                // batch stores no cursor: the one-batch-behind rule holds.
                if let Some(low) = lowest_withheld(&withheld)
                    && sc.scanned.saturating_sub(low) >= RESOLVE_GAP_BLOCKS
                    && last_resolved_min != Some(low)
                {
                    last_resolved_min = Some(low);
                    if let Err(e) = self.resolve_withheld(wallet, &mut withheld, Some(floor)) {
                        // P7-S8-7 (item 4): an error exit sends the owed
                        // one first.
                        let _ = self.settle_owed_balances();
                        return Err(e);
                    }
                }
                // P6-X69e (X64a review F2): a range that ends at the tip ends
                // with its session, not at its top block: X64a's batch cap
                // closes a batch that reached the tip while the later
                // passes (growth, defence, audit) are still owed. Below the
                // tip the session is left on purpose, as before: its later
                // passes would come only after the rest of the chain, which
                // the scan from the marker reads anyway. A batch that
                // brings neither a block nor an event ends it as well.
                let idle = sc.scanned < cursor && sc.events.is_empty();
                let last = sc.done || (at_end && (to < self.tip.height || idle));
                behind = Some(match lowest_withheld(&withheld) {
                    Some(h) => sc.scanned.min(h.saturating_sub(1)),
                    None => sc.scanned,
                })
                .filter(|b| *b >= floor);
                if last {
                    break;
                }
                // Not at the range's top: P6-X60's last line is said below.
                if !at_end {
                    self.emit_sync(
                        SyncPhase::Scanning,
                        sc.scanned,
                        self.tip.height.max(to),
                        None,
                    );
                }
                cursor = sc.scanned + 1;
            }
            // P7-S8-7 (item 4): the pass ends — a range that ended by its
            // `at_end` rule (no `ScanDone` in the last batch) may owe the
            // last batch's balance; a `ScanDone` last batch already
            // computed it, so this is a no-op there.
            self.settle_owed_balances()?;
            // Review r1 C2: with the re-check's own floor, so a booked
            // payee's mark that widens the window empties the cursor in
            // the mark's transaction, and the gain check comes BEFORE the
            // stop return: a quit right after the resolve must not leave
            // a cursor that stands for a narrower window.
            self.resolve_withheld(wallet, &mut withheld, Some(floor))?;
            let after = wallet.watch().map_err(Self::map_side)?;
            if watch_gained(&watch, &after) {
                self.note_growth_floor(floor)?;
                if let Err(e) = self.side.extend_watch(&after) {
                    if stopping() {
                        // Closing: the floor is stored and the cursor is
                        // empty; the next start adopts the stored watch.
                        return Ok(Recheck::Held);
                    }
                    return Err(Self::map_side(e));
                }
                self.set_watch(after);
                watch = self.watch.clone();
                grew = true;
            }
            if stopping() {
                return Ok(Recheck::Held);
            }
            if grew {
                // P6-X69e (C4): a mark of this pass may have lowered it.
                floor = self.growth_floor()?.map_or(floor, |f| f.min(floor));
                first = floor.saturating_add(1);
                continue;
            }
            // P3-H7's cap for a payment the peers withheld in the range
            // and no full block settled: the marker goes below it, so the
            // scan re-asks it (the only case in which the re-check lowers
            // the marker).
            let capped = lowest_withheld(&withheld);
            if let Some(low) = capped {
                self.rollback_scanned_height(low.saturating_sub(1))?;
            }
            self.clear_growth_floor()?;
            if capped.is_none() {
                // P6-X60's rule, kept: the one line at the range's top is
                // the last one, said only now that nothing more follows
                // (the import screen settles on it). Below the tip (a
                // re-check resumed at a start, before the scan goes on) it
                // is just this range's end.
                set_scan_pass(None);
                self.emit_sync(SyncPhase::Scanning, to, self.tip.height.max(to), None);
            }
            self.recheck_cap_warned = false;
            return Ok(Recheck::Done);
        }
        // Still growing after the pass cap: the floor stays, the next
        // round goes on. Review r1 C9: said once (the startup ends on
        // `Scanning` here, and a one-shot caller needs to hear why), not
        // again by every later round that reaches the cap.
        if !std::mem::replace(&mut self.recheck_cap_warned, true) {
            self.on_event(SpvEvent::ScanWarning {
                message: format!(
                    "scan: wallet watch set still growing after {SCAN_GROWTH_MAX_PASSES} passes — \
                     progress kept, the next sync resumes from the last scanned batch"
                ),
            })?;
        }
        Ok(Recheck::Held)
    }

    /// P4-A6-2: persist the scan resume point (`scanned_height`) — called
    /// per scan batch and after a clean scan. Best-effort: a write failure
    /// only means the next start rescans from an older height, never skips.
    /// Never for a backward move (a fork, a growth rollback): that goes
    /// through [`Self::rewind_scanned_height`], which fails (P6-X15).
    fn persist_scanned_height(&self, height: u64) {
        let Some(path) = self.wallet_db.as_deref() else {
            return;
        };
        if let Err(e) = self.write_setting(path, "scanned_height", &height.to_string()) {
            eprintln!("spv: persisting scanned_height failed: {e} (older resume = safe rescan)");
        }
    }

    /// P6-X69: store the re-check cursor. Best-effort like the marker: a
    /// failed write leaves an older cursor, which only re-checks more.
    fn persist_recheck_cursor(&self, cursor: Option<u64>) {
        let (Some(path), Some(cursor)) = (self.wallet_db.as_deref(), cursor) else {
            return;
        };
        if let Err(e) = self.write_setting(path, RECHECK_CURSOR_KEY, &cursor.to_string()) {
            eprintln!("spv: persisting the re-check progress failed: {e} (older = safe re-check)");
        }
    }

    /// P6-V41a (finding 057 item 3): run `f` on the settings of the wallet
    /// db at `path` — through the ledger's long-lived connection when it is
    /// that same file (no open, cached statements, and inside the batch
    /// transaction while one is open), else through a fresh (counted) open
    /// as before.
    fn with_settings<T>(
        &self,
        path: &Path,
        f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        if let Some(l) = self.ledger.as_ref().filter(|l| l.db().path() == path) {
            return f(l.db().conn()).map_err(|e| e.to_string());
        }
        let db = open_wallet_db(path).map_err(|e| e.to_string())?;
        let out = f(db.conn()).map_err(|e| e.to_string());
        forget_prepared(db.conn());
        out
    }

    /// Whether a settings write at `path` lands in the open batch
    /// transaction (it commits with the batch) or commits on its own.
    fn settings_in_batch_tx(&self, path: &Path) -> bool {
        self.batch_tx_open && self.ledger.as_ref().is_some_and(|l| l.db().path() == path)
    }

    /// One settings write (see [`Self::with_settings`]).
    fn write_setting(&self, path: &Path, key: &str, value: &str) -> Result<(), String> {
        let in_tx = self.settings_in_batch_tx(path);
        self.with_settings(path, |c| settings_set_on(c, key, value))?;
        if !in_tx {
            bump(|c| c.txs_committed += 1);
        }
        Ok(())
    }

    /// One settings read (see [`Self::with_settings`]); a failed read is
    /// unset.
    /// The stored scan resume point (`scanned_height`); `None` without a
    /// wallet db or a readable value.
    fn stored_marker(&self) -> Option<u64> {
        let path = self.wallet_db.as_deref()?;
        self.read_setting(path, "scanned_height")
            .and_then(|s| s.parse::<u64>().ok())
    }

    fn read_setting(&self, path: &Path, key: &str) -> Option<String> {
        self.with_settings(path, |c| settings_get_on(c, key))
            .ok()
            .flatten()
    }

    /// P6-V41a (finding 057 item 3): open the scan batch's one transaction
    /// on the ledger's connection. `BEGIN IMMEDIATE` takes the write lock up
    /// front (waiting out the busy timeout like any writer), so the batch
    /// never fails half-way on a stale read snapshot. Opened only after the
    /// batch's `mark_paid` rows (written on the Core runtime's connection)
    /// committed, and nothing inside the batch writes through another
    /// connection. Best-effort: when it cannot open, the batch applies
    /// event by event as before (each event its own transaction).
    fn begin_batch_tx(&mut self) {
        if self.batch_tx_open {
            return;
        }
        let Some(l) = self.ledger.as_mut() else {
            return;
        };
        let conn = l.db().conn();
        if !conn.is_autocommit() {
            return;
        }
        match cached(conn, "BEGIN IMMEDIATE").and_then(|mut s| s.execute([])) {
            Ok(_) => {
                self.batch_tx_open = true;
                // P6-X150: until the transaction ends.
                l.hold_header_times();
            }
            Err(e) => {
                eprintln!(
                    "spv: opening the scan batch transaction failed ({e}); applying per event"
                )
            }
        }
    }

    /// Commit the open batch transaction (a no-op without one). On failure
    /// nothing of the batch is stored — neither its rows nor its marker —
    /// so the deferred emissions are dropped and the error stops the scan:
    /// the next scan re-covers the batch from the last committed marker.
    /// Continuing would let a later batch commit a marker past rows that
    /// were never stored.
    fn commit_batch_tx(&mut self) -> Result<(), CoreError> {
        if !std::mem::take(&mut self.batch_tx_open) {
            return Ok(());
        }
        let Some(l) = self.ledger.as_mut() else {
            return Ok(());
        };
        l.release_header_times();
        let conn = l.db().conn();
        // A statement inside the batch rolled the whole transaction back
        // (`RAISE(ROLLBACK)`, a full disk, an I/O error): it is gone.
        let gone = conn.is_autocommit();
        let failed = if gone {
            Some("the transaction was rolled back".to_owned())
        } else {
            cached(conn, "COMMIT")
                .and_then(|mut s| s.execute([]))
                .err()
                .map(|e| {
                    let _ = conn.execute_batch("ROLLBACK");
                    e.to_string()
                })
        };
        match failed {
            None => {
                bump(|c| c.txs_committed += 1);
                Ok(())
            }
            Some(why) => {
                self.scan_batch = None;
                Err(CoreError::Other(format!(
                    "spv: a scan batch was not stored ({why}); the next scan re-covers it from the last stored resume point"
                )))
            }
        }
    }

    /// P6-X83 fix round 1 (review C1): close whatever a panicked round left
    /// open before the runtime goes back to the slot. A panic inside a scan
    /// batch leaves its `BEGIN IMMEDIATE` open on the ledger's connection
    /// and `scan_batch` set; put back like that, a later own send's record
    /// (`Ledger::apply` is a SAVEPOINT) landed inside the uncommitted
    /// transaction and was lost on exit, its `announce_own` only queued the
    /// txid (no events), and the write lock blocked every other connection
    /// for the session. Any transaction still open on the connection is
    /// rolled back — the batch's rows and its resume marker; the next scan
    /// re-covers it from the last stored marker, as after a failed
    /// [`Self::commit_batch_tx`] — and the batch's deferred emissions are
    /// dropped with it. A no-op when nothing is open.
    fn abandon_scan_batch(&mut self) {
        self.scan_batch = None;
        self.batch_tx_open = false;
        let Some(l) = self.ledger.as_mut() else {
            return;
        };
        l.release_header_times();
        let conn = l.db().conn();
        if conn.is_autocommit() {
            return;
        }
        if let Err(e) = conn.execute_batch("ROLLBACK") {
            eprintln!("spv: rolling back a panicked round's open transaction failed ({e})");
        }
    }

    /// P5-A0-F2: attach the wallet's ledger + settings db when a wallet
    /// APPEARED after this runtime's `ensure_spv` — created mid-run, or
    /// restored after an in-process restart onto a dir that held no
    /// wallet yet. `ensure_spv` captures both from the Core runtime
    /// exactly once (while `rt.spv` is still `None`); a runtime built
    /// while no wallet existed keeps `ledger` and `wallet_db` `None`
    /// forever, and while they are `None` the appeared wallet is blind:
    /// `apply_ledger` drops every delivered scan event, and the resume
    /// point never persists (`LiveSide::pump`'s step 2 reads
    /// `scanned_height` from that same db and would never scan a later
    /// block). Re-resolve the wallet db the way `ensure_spv` does —
    /// from the live Core runtime: `create_wallet` sets `rt.db`, so the
    /// first pump round after creation attaches the real files. A
    /// round where the runtime still shows `None` (creation in flight)
    /// simply retries next round. P5-FX-004c adds a second call site —
    /// the startup SCAN phase itself: when the sequence reaches it with
    /// a non-empty watch but a wallet-less runtime (the wallet was
    /// created mid-sequence, before `ensure_spv` could see it), the
    /// attach happens there instead, so the scan's per-batch resume
    /// persistence is already live; without a live Core (standalone
    /// test runtimes) the `NotStarted` result is swallowed and the
    /// phase proceeds exactly as before.
    ///
    /// P6-X65: both sites call it through [`Self::attach_appeared_wallet`],
    /// which says a failing attach once.
    fn try_attach_appeared_wallet(&mut self) -> Result<(), CoreError> {
        if self.ledger.is_some() && self.wallet_db.is_some() {
            return Ok(());
        }
        let Some((path, params)) = crate::core::with_runtime(|rt| {
            Ok(rt.db.as_ref().map(|d| (d.path().to_path_buf(), rt.params)))
        })?
        else {
            return Ok(());
        };
        if self.wallet_db.is_none() {
            self.wallet_db = Some(path.clone());
            // P6-X19: another db — its growth floor is read afresh.
            self.growth_floor = None;
            self.scan_covered = false;
        }
        if self.ledger.is_none() {
            let ledger = open_ledger(&path, params).map_err(|e| {
                CoreError::Other(format!("spv: attach appeared-wallet ledger: {e}"))
            })?;
            self.ledger = Some(ledger);
            // P6-X45: this ledger never saw the tip the header pass
            // established — the startup Headers phase and the `Tip` arm
            // applied theirs while `ledger` was still `None`, and a fresh
            // (restored / imported) wallet's chain context has no tip at
            // all. Booking the scan against that reads every coinbase /
            // smartnode-reward coin as immature (the ledger's rule for "no
            // tip"), however old it is: Home showed Available 0 and the
            // whole balance as locked until some later tip arrived. Hand
            // the ledger the runtime's tip BEFORE anything is booked, the
            // way startup does (header time first, then the tip). Maturity
            // itself is untouched: a coin short of its confirmations at
            // this tip stays immature. No tip yet (a standalone runtime
            // before its header pass): nothing to hand over.
            //
            // Review C1: the ledger is kept only once the hand-over has
            // landed. Both calls write to the wallet db and can fail (a
            // locked db past the busy timeout); a ledger kept without its
            // tip would make every later attach return early above, and
            // the next round would book into the tip-less ledger after
            // all. On an error the ledger is dropped, so the next attach
            // (the next round, or the startup retry) opens it again and
            // hands the tip over again; both calls are safe to repeat.
            if let Err(e) = self.hand_tip_to_attached_ledger() {
                self.ledger = None;
                return Err(e);
            }
            // P6-X45b (X45 review, outside note 1): a wallet file that
            // arrives with unmined own sends (a backup restored while the
            // app runs) puts them back into the rebroadcast registry now,
            // as a startup does; before, they waited for a restart and
            // were neither rebroadcast nor dropped by the 48 h rule. A
            // read error drops the ledger like a failed hand-over, so the
            // next attach reads again (the reload skips what it tracks).
            match self.reload_own_unmined() {
                // P6-X80 (X45b-d1 review C2): this round's mempool step ran
                // with the old, empty watch. The 48 h drop waits for a look
                // with this wallet's watch (see `mempool_look_owed`).
                Ok(n) if n > 0 => self.mempool_look_owed = true,
                Ok(_) => {}
                Err(e) => {
                    self.ledger = None;
                    return Err(e);
                }
            }
            // P6-X45b review C5: the attach is complete; say once what the
            // wallet holds. P6-X56 (X45b-d2 review C3): a send whose first
            // broadcast is still out, or whose undo is queued, is left out:
            // if it is refused and undone, only a `BalanceChanged` follows,
            // and Activity would keep a Pending row for a send that is
            // gone. A send that goes out is announced by its own broadcast.
            let unsettled: Vec<Txid> = crate::core::with_runtime(|rt| {
                Ok(rt
                    .own_in_flight
                    .iter()
                    .chain(&rt.pending_undone)
                    .copied()
                    .collect())
            })
            .unwrap_or_default();
            self.announce_attached(&unsettled);
        }
        Ok(())
    }

    /// P6-X65 (X45-d1 review C2): [`Self::try_attach_appeared_wallet`],
    /// with a failure said. Before, an attach that failed every round (a
    /// write-locked or failing wallet db) was one log line per round, and
    /// the snapshot kept the wallet-less startup's `SteadyState`: a wallet
    /// restored while the app runs read synced with nothing scanned. The
    /// error is still returned (the round fails and the next one retries,
    /// as before). `NotStarted` (no live Core: the standalone runtimes the
    /// startup site swallows it for) is not a failure. Any `Ok` ends a
    /// failing spell: the wallet is attached, or there is none to attach.
    fn attach_appeared_wallet(&mut self) -> Result<(), CoreError> {
        match self.try_attach_appeared_wallet() {
            Ok(()) => {
                self.attach_landed();
                Ok(())
            }
            Err(CoreError::NotStarted) => Err(CoreError::NotStarted),
            Err(e) => {
                self.attach_failed();
                Err(e)
            }
        }
    }

    /// P6-X65: an attach failed. The first failure of a spell sends the one
    /// [`ATTACH_FAILED_WARNING`] and tells the snapshot that nothing of the
    /// wallet is scanned (`Scanning` from 0 to the tip, the reason in
    /// `last_error`); later failures add nothing until an attach succeeds.
    fn attach_failed(&mut self) {
        if self.attach_failing {
            return;
        }
        self.attach_failing = true;
        self.emit(Event::Warning(CoreWarning::Message(
            ATTACH_FAILED_WARNING.to_owned(),
        )));
        self.emit_sync(SyncPhase::Scanning, 0, self.tip.height, None);
    }

    /// P6-X65: an attach succeeded (or there is no wallet left to attach):
    /// the spell is over. The next `Sync` (after a landed attach, the
    /// wallet's scan or its hold speaks in the same round) reads as sent,
    /// with no reason, and a later failure warns again.
    fn attach_landed(&mut self) {
        self.attach_failing = false;
    }

    /// P6-X45b (review C5): the wallet's ledger was just attached. Emit
    /// its `BalanceChanged` once, then one `TxChanged` per unmined own send
    /// that has a row. A send recorded on the wallet db while no ledger was
    /// attached ([`spv_record_own`]'s db branch) got no event of its own
    /// ([`Self::announce_own`] reads no summary without a ledger), and the
    /// attach emitted none either (an appear scan that books nothing emits
    /// nothing), so Home and the history stayed stale until some other
    /// event. Best-effort, as every event read is: a failed read emits
    /// nothing for its part and never fails the attach.
    ///
    /// P6-X56: the ids in `unsettled` (first broadcast still out, or undo
    /// queued) get no `TxChanged` here.
    fn announce_attached(&mut self, unsettled: &[Txid]) {
        let ids: Vec<Txid> = self
            .own
            .entries
            .keys()
            .copied()
            .filter(|id| !unsettled.contains(id))
            .collect();
        if let Some(batch) = &mut self.scan_batch {
            // An open scan batch emits at its close (one balance, then
            // the rows), like `announce_own`.
            batch.extend(ids);
            return;
        }
        let Some(l) = &self.ledger else {
            return;
        };
        // (d1 review C1) The tip hand-over just before this emitted the
        // same balance; this one stays for a runtime with no tip yet
        // (`tip.height == 0`), where the hand-over applies nothing.
        match l.balances() {
            Ok(b) => self.emit(Event::BalanceChanged(map_balances(b))),
            Err(e) => {
                eprintln!("spv: balance read after the wallet attach failed: {e}");
                return;
            }
        }
        if ids.is_empty() {
            return;
        }
        // (d1 review C3) A failed summary read is said, as `announce_own`
        // and `flush_scan_batch` say it; an id without a row says nothing.
        let warn = |e: CoreError| {
            self.emit(Event::Warning(CoreWarning::Message(format!(
                "event summary read: {e}"
            ))))
        };
        match crate::queries::summaries_for(l, &ids) {
            Ok(slots) => {
                for slot in slots.into_iter().flatten() {
                    match slot {
                        Ok(s) => self.emit(Event::TxChanged(s)),
                        Err(e) => warn(e),
                    }
                }
            }
            Err(e) => warn(e),
        }
    }

    /// P6-X45: give the ledger [`Self::attach_appeared_wallet`] just opened
    /// the runtime's tip: the tip header's verified time first, then the
    /// tip itself, as the startup Headers phase does.
    ///
    /// Review C2: the PoW frontier is capped at the tip height. A `Reorg`
    /// that arrived while no ledger was attached lowered `tip.height` only
    /// (the ledger's own reorg clamp never ran, and `tip.hash` still names
    /// the abandoned block, so the header time is a no-op then); without
    /// the cap the new ledger would hold a frontier above the fork and
    /// could later show new-branch rows as Final by depth too early.
    fn hand_tip_to_attached_ledger(&mut self) -> Result<(), CoreError> {
        if self.tip.height == 0 {
            return Ok(());
        }
        self.note_verified_header_time(self.tip.height, self.tip.hash)?;
        self.apply_ledger(&LedgerEvent::Tip {
            height: self.tip.height,
            pow_verified_through: self.tip.pow_verified_through.min(self.tip.height),
            chainlocked_height: self.tip.chainlocked_height,
        })
    }

    /// P4-B1-F11 decision 2: the wallet database path for the catch-up
    /// tail bookkeeping — the explicit `wallet_db` (production wires it
    /// in `ensure_spv`), else the ledger's own db (standalone test
    /// runtimes pass a ledger but no db path).
    fn catchup_db_path(&self) -> Option<&Path> {
        if let Some(path) = &self.wallet_db {
            return Some(path.as_path());
        }
        self.ledger.as_ref().map(|ledger| ledger.db().path())
    }

    /// P4-B1-F11 decision 2: read the persisted `catchup_unchecked_from`
    /// — the lowest full-block tail height a previous session planned
    /// but never fetched (a deadline-cut pass or a killed process
    /// leaves it set). Absent or unparseable = unset.
    fn catchup_unchecked_from(&self) -> Option<u64> {
        let path = self.catchup_db_path()?;
        self.read_setting(path, "catchup_unchecked_from")
            .and_then(|value| value.parse::<u64>().ok())
    }

    /// P6-X123: the height up to which the full-block tail is read, or on the
    /// record as unread (`catchup_unchecked_from`). Absent or unparseable =
    /// unset.
    fn hidden_through(&self) -> Option<u64> {
        let path = self.catchup_db_path()?;
        self.read_setting(path, HIDDEN_THROUGH_KEY)
            .and_then(|value| value.parse::<u64>().ok())
    }

    /// Persist [`Self::hidden_through`] (mainnet); best-effort, like the tail's
    /// key (a failed write only makes the next session read more). Written
    /// after that key, never before.
    fn persist_hidden_through(&self, height: u64) {
        if self.hidden_list.is_none() {
            return;
        }
        let Some(path) = self.catchup_db_path() else {
            return;
        };
        if let Err(e) = self.write_setting(path, HIDDEN_THROUGH_KEY, &height.to_string()) {
            eprintln!("spv: persisting {HIDDEN_THROUGH_KEY} failed: {e} (read again = safe)");
        }
    }

    /// P4-B1-F6 decision 1: freeze the range `(floor, tip]` of a scan that
    /// begins at `start` — the full-block catch-up reads its tail
    /// ([`Self::tail_heights`]). The tip keeps growing after this point; those
    /// blocks' hidden txs arrive through the mempool (F5's waiting path), and
    /// on mainnet the range grows with the marker too (P6-X123,
    /// [`Self::extend_catchup`]).
    ///
    /// P4-B1-F11 decision 2: the floor goes down to a previous session's
    /// unread tail — a deadline-cut or killed pass left
    /// `catchup_unchecked_from` below the persisted `scanned_height` — and the
    /// lowest planned tail height is persisted, so a process killed before its
    /// first pass leaves the tail set for the next session.
    ///
    /// P6-X123 (mainnet): and down to [`Self::hidden_through`], for a block a
    /// session scanned but was closed before reading.
    fn freeze_catchup(&mut self, start: u64) {
        let mut floor = start.saturating_sub(1);
        if let Some(key) = self.catchup_unchecked_from() {
            floor = floor.min(key.saturating_sub(1));
        }
        if self.hidden_list.is_some()
            && let Some(through) = self.hidden_through()
        {
            floor = floor.min(through);
        }
        self.catchup_range = Some((floor, self.tip.height));
        self.tail_checked = floor;
        self.persist_catchup_unchecked();
    }

    /// P6-X123 (mainnet): the blocks scanned since the range was frozen belong
    /// to it too: a hidden tx that was mined while the app had no peer, slept
    /// or was still in its first scan never came through the mempool. Not in a
    /// fast-restored session, which keeps its lag span: the next start reads
    /// them ([`Self::hidden_through`]).
    fn extend_catchup(&mut self) {
        if self.hidden_list.is_none() || self.fast_restored {
            return;
        }
        let Some((floor, top)) = self.catchup_range else {
            return;
        };
        let Some(marker) = self.stored_marker().map(|m| m.min(self.tip.height)) else {
            return;
        };
        // Stored with the pass that reads them: until then the next start
        // begins at the stored height.
        self.catchup_range = Some((floor, top.max(marker)));
    }

    /// The heights of the full-block tail of `(floor, tip]` above `after`,
    /// ascending. P6-X123: on mainnet the listed heights (a block of a future
    /// or an asset transaction, up to the list's end) and then every height;
    /// on any other chain the last `catchup_window` heights (P4-B1-F6).
    fn tail_heights(&self, floor: u64, tip: u64, after: u64) -> impl Iterator<Item = u64> + '_ {
        let after = after.max(floor);
        let (listed, dense): (&[u64], u64) = match &self.hidden_list {
            Some(list) => (list.listed(after, tip), list.end()),
            None => {
                let take = tip.saturating_sub(floor).min(self.catchup_window);
                (&[], tip.saturating_sub(take))
            }
        };
        listed
            .iter()
            .copied()
            .chain(dense.max(after).saturating_add(1)..=tip)
    }

    /// The lowest tail height that is not checked.
    fn first_unread(&self) -> Option<u64> {
        let (floor, tip) = self.catchup_range?;
        self.tail_heights(floor, tip, self.tail_checked)
            .find(|height| !self.hidden_checked(*height))
    }

    /// P6-X123 (mainnet): this runtime has a list and can read blocks.
    fn reads_hidden_list(&self) -> bool {
        self.hidden_list.is_some() && self.hidden_fetcher.is_some() && self.chain_dir.is_some()
    }

    /// P6-X123 (mainnet): blocks of the tail are unread: the wallet may hold a
    /// coin a future spent, or miss one, so the scan is not settled. A paused
    /// scan, a runtime that cannot read blocks and a fast restore (the server
    /// proved the history) owe nothing here.
    fn tail_owed(&self) -> bool {
        self.reads_hidden_list()
            && !self.fast_restored
            && !rl_spv::scan::scanner::scan_paused()
            && self.first_unread().is_some()
    }

    /// The tail heights from `from` up may be unchecked again.
    fn uncheck_tail(&mut self, from: u64) {
        self.tail_checked = self.tail_checked.min(from.saturating_sub(1));
    }

    /// A reorg replaced the blocks above `fork`: their full blocks are unread
    /// (P6-X98). P6-X123 (mainnet): the new ones are read whether or not this
    /// session's range held the old ones, and the next session knows.
    fn hidden_reorged(&mut self, fork: u64) {
        self.hidden_fetched.retain(|h| *h <= fork);
        self.uncheck_tail(fork.saturating_add(1));
        if self.hidden_list.is_none() {
            return;
        }
        if self.fast_restored {
            if self.hidden_through().is_some_and(|t| t > fork) {
                self.persist_hidden_through(fork);
            }
        } else if let Some((floor, top)) = self.catchup_range {
            self.catchup_range = Some((floor.min(fork), top));
            self.persist_catchup_unchecked();
        }
    }

    /// P4-B1-F11 decision 2: persist (or clear) `catchup_unchecked_from`,
    /// the lowest tail height of the frozen catch-up range not yet in
    /// `hidden_fetched`. At the freeze nothing in the tail is fetched, so
    /// it is the lowest PLANNED tail height; after each pass it is what
    /// the pass left unfetched — a failed fetch and a missing header both
    /// count as unchecked (only verified blocks join `hidden_fetched`), and
    /// so does a block owed a second read ([`Self::hidden_checked`]).
    /// Cleared (empty value — the settings table has no delete) once the
    /// whole tail is fetched, or with the range itself (a fast restore).
    /// Best-effort, like `persist_scanned_height`: a write failure only
    /// makes the tail re-fetch (safe), never skip.
    fn persist_catchup_unchecked(&mut self) {
        let unchecked = self.first_unread();
        if let Some((floor, tip)) = self.catchup_range {
            // Everything below is checked: the next walk begins here.
            let checked = unchecked.map_or(tip, |h| h.saturating_sub(1));
            self.tail_checked = self.tail_checked.max(checked.max(floor));
        }
        let Some(path) = self.catchup_db_path() else {
            return;
        };
        let value = unchecked
            .map(|height| height.to_string())
            .unwrap_or_default();
        if let Err(e) = self.write_setting(path, "catchup_unchecked_from", &value) {
            eprintln!(
                "spv: persisting catchup_unchecked_from failed: {e} (the tail re-fetches next session = safe)"
            );
            return;
        }
        // A fast-restored session does not read the blocks that come later.
        if let Some((_, top)) = self.catchup_range
            && !self.fast_restored
        {
            self.persist_hidden_through(top);
        }
    }

    /// Resolve a persisted `birthday` (unix seconds) to a height: the
    /// highest stored header whose `time ≤ birthday`. Binary search over
    /// `[base ..= tip]`. Block times are NOT strictly monotone: Core only
    /// enforces `nTime > MTP(prev)` (P4-B1-R6 finding 2), but the search
    /// never returns a header newer than `birthday`, so a dip can only make
    /// it under-estimate (an earlier start, never a skipped block). Returns `None`
    /// when there is no chain dir / store, or no header predates the
    /// birthday (the caller falls through the priority chain).
    fn birthday_height(&self, birthday: u64) -> Option<u64> {
        let dir = self.chain_dir.as_deref()?;
        // P4F-15 (finding 031): the round's shared store — the binary
        // search reads it read-only, and it stays warm for the next
        // reader.
        rl_spv::live::shared_store::SharedStore::for_dir(dir)
            .with_store(|store| {
                let base = store.dat.base_height();
                let tip = store.dat.tip_height()?;
                if tip < base {
                    return None;
                }
                let time_at = |h: u64| -> Option<u32> {
                    let raw = store.dat.raw_at(h)?;
                    BlockHeader::decode(&mut Decoder::new(&raw))
                        .ok()
                        .map(|bh| bh.time)
                };
                let mut lo = base;
                let mut hi = tip;
                let mut best = None;
                while lo <= hi {
                    let mid = lo + (hi - lo) / 2;
                    match time_at(mid) {
                        Some(t) if (t as u64) <= birthday => {
                            best = Some(mid);
                            lo = mid + 1;
                        }
                        // Too new, or (shouldn't happen) missing header: go left.
                        Some(_) | None => {
                            if mid == 0 {
                                break;
                            }
                            hi = mid - 1;
                        }
                    }
                }
                best
            })
            .ok()
            .flatten()
    }

    // -- electrum fast restore (P4-A1-3) ------------------------------------

    /// Whether a previous sync already persisted a clean-scan resume
    /// point (`scanned_height`). Only a wallet without one — a fresh
    /// restore, whose `scan_from` is 1 — takes the Electrum fast path
    /// (decision 1); an incremental scan resumes from P2P as always.
    fn has_scanned_height(&self) -> bool {
        let Some(path) = self.wallet_db.as_deref() else {
            return false;
        };
        self.read_setting(path, "scanned_height")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some()
    }

    /// The checkpoint anchor for heights below the store's base
    /// (decision 2): on mainnet the newest row of the embedded table —
    /// the value `checkpoint_prefix_root` pins — and on regtest the
    /// genesis itself (prefix `[0..=0]`; regtest embeds no checkpoint
    /// table, so its store always starts at base 0).
    fn electrum_anchor(chain: Chain) -> Option<CheckpointAnchor> {
        match chain {
            // P6-X128: the newest row of the table the header store starts
            // from, never Core's own list (its newest is 1,352,257): a server
            // refuses a proof whose block is above the anchor, so every
            // payment between that height and the store's base failed the
            // whole Fast import.
            Chain::Mainnet => {
                rl_spv::live::LiveNet::newest_mainnet_checkpoint().map(|cp| CheckpointAnchor {
                    height: cp.height,
                    root: cp.merkle_root,
                })
            }
            Chain::Regtest => Some(CheckpointAnchor {
                height: 0,
                root: Params::REGTEST.genesis_hash,
            }),
        }
    }

    /// Decode a 160-hex-char header string, wire byte order — exactly as
    /// the server sent it (rule 7: no reversal here).
    fn electrum_header_bytes(hex: &str) -> Option<Vec<u8>> {
        if hex.len() != 160 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = Vec::with_capacity(80);
        for i in (0..160).step_by(2) {
            let hi = (hex.as_bytes()[i] as char).to_digit(16)?;
            let lo = (hex.as_bytes()[i + 1] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
        }
        Some(out)
    }

    /// The watch set's watched hash160s as Electrum scripthashes (display
    /// hex) — the whole gap window, one p2pkh script per address
    /// (decision 1: "both chains, the gap window").
    fn electrum_scripthashes(watch: &WatchSet) -> Vec<(Hash160, String)> {
        watch
            .hash160s
            .iter()
            .map(|h| {
                let mut script = vec![0x76u8, 0xa9, 0x14];
                script.extend_from_slice(h.as_bytes());
                script.extend_from_slice(&[0x88, 0xac]);
                (
                    *h,
                    rl_electrum::scripthash_of_script(&script).to_display_hex(),
                )
            })
            .collect()
    }

    /// One `host:port` server entry as an [`Endpoint`] (decision 4): port
    /// 50002 is the TLS family (50001 plain TCP); a SOCKS5 URL routes the
    /// connection through the proxy with the target host handed on (the
    /// same shape `rl-p2p` uses for peer connections).
    fn electrum_endpoint(server: &str, socks5: Option<&str>) -> Option<Endpoint> {
        let (host, port) = server.rsplit_once(':')?;
        if host.is_empty() {
            return None;
        }
        let port = port.parse().ok()?;
        let tls = port == 50002;
        match socks5 {
            Some(url) => {
                let inner = url.strip_prefix("socks5://")?;
                let (ph, pp) = inner.rsplit_once(':')?;
                let pp = pp.parse().ok()?;
                let proxy = ProxyAddr {
                    host: ph.to_string(),
                    port: pp,
                };
                if tls {
                    Some(Endpoint::socks5_tls(&proxy, host, port))
                } else {
                    Some(Endpoint::socks5_tcp(&proxy, host, port))
                }
            }
            None => {
                if tls {
                    Some(Endpoint::tls(host, port))
                } else {
                    Some(Endpoint::tcp(host, port))
                }
            }
        }
    }

    /// Cross-check the server's tip against ours (P4F-6, finding 013 —
    /// decision: a server at most 2 blocks behind ours is accepted; 3 or
    /// more behind is a `TipMismatch`, P4F-6-F1):
    ///
    /// 1. `blockchain.headers.subscribe` reports the server's own tip
    ///    `(height, hash)` — a server that has not yet indexed our
    ///    newest block answers `block.header(our tip)` with a JSON-RPC
    ///    error, but it always knows its own tip. The subscription is
    ///    only used to read the tip; [`ElectrumClient::headers_unsubscribe`]
    ///    ends it on servers that know the method (protocol 1.4 does
    ///    not); the client skips a new-block push that still lands
    ///    between the replies of a later burst (P6-X128).
    /// 2. A server 3 or more blocks behind us is a disagreement
    ///    (`TipMismatch`): it cannot prove any entry at or above its
    ///    height, and the lag exceeds the accepted 2-block window
    ///    (before, the `block.header` JSON-RPC error was an exchange
    ///    error instead).
    /// 3. Otherwise its tip hash must be on our chain: at equal
    ///    heights it must equal our tip hash; if we are 1–2 ahead it
    ///    must equal the hash of the stored header at the server's
    ///    height (we hold those — this covers an index that lags by a
    ///    block or two); if the server is ahead we ask for the plain
    ///    form of `block.header(our tip)` and require the header to
    ///    hash to our tip hash, as before (we cannot confirm a tip
    ///    above ours from the store).
    ///
    /// The server's tip height is returned: when the server was accepted
    /// behind us it is the restore's resume point (the blocks above it
    /// up to ours get the full-block catch-up, P4F-6-F1); the caller
    /// clamps it to our own tip when the server is at or ahead of us.
    async fn electrum_tip_check(
        &self,
        client: &mut ElectrumClient,
        held: &StoreHeldHeaders,
    ) -> Result<u64, FastRestoreError> {
        let (server_tip, server_tip_hash) = client
            .headers_subscribe()
            .await
            .map_err(|e| FastRestoreError::from_client("headers.subscribe", e))?;
        // Best effort: end the subscription (see the doc above).
        let _ = client.headers_unsubscribe().await;

        match self.tip.height.cmp(&server_tip) {
            std::cmp::Ordering::Equal => {
                if !self
                    .tip
                    .hash
                    .to_display_hex()
                    .eq_ignore_ascii_case(&server_tip_hash)
                {
                    return Err(FastRestoreError::TipMismatch(format!(
                        "electrum tip mismatch: server's tip hash at height {} is {server_tip_hash} but ours is {}",
                        self.tip.height,
                        self.tip.hash.to_display_hex(),
                    )));
                }
                Ok(server_tip)
            }
            std::cmp::Ordering::Greater => {
                // P4F-6-F1 decision 1: more than 2 blocks behind is a
                // disagreement — the server cannot prove any entry above
                // its tip, and the gap exceeds the accepted lag window.
                if self.tip.height - server_tip > 2 {
                    return Err(FastRestoreError::TipMismatch(format!(
                        "electrum tip mismatch: the server is {} blocks behind us (its tip {} vs ours {}) — more than 2 blocks behind is a disagreement",
                        self.tip.height - server_tip,
                        server_tip,
                        self.tip.height,
                    )));
                }
                // The server is behind us (by 1 or 2): its tip must be
                // one of our headers — checked against the store.
                let stored =
                    rl_electrum::HeldHeaders::header_at(held, server_tip).ok_or_else(|| {
                        FastRestoreError::Exchange(format!(
                            "header store has no header at server tip height {server_tip}"
                        ))
                    })?;
                if !stored
                    .hash()
                    .to_display_hex()
                    .eq_ignore_ascii_case(&server_tip_hash)
                {
                    return Err(FastRestoreError::TipMismatch(format!(
                        "electrum tip mismatch: server's tip hash at height {server_tip} is {server_tip_hash} but ours is {}",
                        stored.hash().to_display_hex(),
                    )));
                }
                Ok(server_tip)
            }
            std::cmp::Ordering::Less => {
                // The server is ahead of us: require the header it
                // holds at our tip height to hash to our tip hash.
                let proof = client
                    .block_header_proof(self.tip.height, 0)
                    .await
                    .map_err(|e| FastRestoreError::from_client("block.header at our tip", e))?;
                let hex = proof.header_hex.ok_or_else(|| {
                    FastRestoreError::Exchange("tip header proof carried no header".into())
                })?;
                let raw = Self::electrum_header_bytes(&hex).ok_or_else(|| {
                    FastRestoreError::TipMismatch(format!(
                        "tip header is not 160 hex chars (got {})",
                        hex.len()
                    ))
                })?;
                let header = BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|e| {
                    FastRestoreError::TipMismatch(format!("tip header does not decode: {e}"))
                })?;
                if header.hash() != self.tip.hash {
                    return Err(FastRestoreError::TipMismatch(format!(
                        "server's header at our tip height {} hashes to {} but ours is {}",
                        self.tip.height,
                        header.hash().to_display_hex(),
                        self.tip.hash.to_display_hex(),
                    )));
                }
                Ok(server_tip)
            }
        }
    }

    /// One Electrum exchange on a connected client (decisions 1+3): the
    /// tip check, then the growth loop — every pass asks the
    /// newly-marked scripthashes (those not yet queried this run) for
    /// their history, proves each entry against the headers we hold, and
    /// marks the paid addresses so the next pass sees a wider window.
    /// The buffered events are returned only when the window is stable
    /// and every asked scripthash proved; any failure discards them all.
    /// The one exception (P6-F011): at the pass cap the window is still
    /// growing, but every pass proved its window's full history, so the
    /// buffer is complete for every window asked — the exchange returns it
    /// with a warning event instead of failing into the P2P fallback. The
    /// last result element says so (P6-X69f): the final window's newest
    /// addresses were never asked, so the caller owes them a re-check.
    /// The fourth result element (P4F-7, finding 009) is the deduped
    /// proven header times for heights below the header store's base —
    /// no stored header exists there, so they feed
    /// `Ledger::note_header_times` directly.
    ///
    /// The first result element is the RESUME POINT (P4F-6-F1 decision
    /// 2): the accepted server's tip when it lags us by 1-2 blocks — its
    /// history has no entries above it, so the blocks between it and our
    /// tip stay for the normal full-block catch-up — and our own tip
    /// when the server is at or ahead of us.
    async fn electrum_exchange_one(
        &mut self,
        client: &mut ElectrumClient,
        wallet: &impl WalletWatch,
        initial_watch: &WatchSet,
        start: u64,
    ) -> Result<(u64, WatchSet, Vec<SpvEvent>, Vec<(u64, i64)>, bool), FastRestoreError> {
        let dir = self
            .chain_dir
            .as_deref()
            .ok_or_else(|| FastRestoreError::Exchange("no chain dir to hold headers".into()))?;
        // P4F-15 (finding 031): the exchange owns its store across the
        // await — a taken handle from the round's shared pool (one
        // fresh open instead of a per-exchange open + full re-read).
        let store = rl_spv::live::shared_store::SharedStore::for_dir(dir)
            .take_store()
            .map_err(|e| FastRestoreError::Exchange(format!("header store open: {e}")))?;
        let held = StoreHeldHeaders {
            store: std::sync::Mutex::new(store),
        };
        if rl_electrum::HeldHeaders::tip(&held) < self.tip.height {
            return Err(FastRestoreError::TipMismatch(format!(
                "header store tip {} is below our tip {} — cannot prove above it",
                rl_electrum::HeldHeaders::tip(&held),
                self.tip.height
            )));
        }
        // The tip cross-check reads the server's own tip via
        // headers.subscribe; a tip up to 2 blocks behind ours is
        // confirmed against `held` (P4F-6, finding 013), and the height
        // comes back as this exchange's resume point when it lags
        // (P4F-6-F1).
        let server_tip = self.electrum_tip_check(client, &held).await?;
        let anchor = Self::electrum_anchor(self.chain).ok_or_else(|| {
            FastRestoreError::Exchange("no checkpoint anchor below the header store base".into())
        })?;

        let mut watch = initial_watch.clone();
        let mut events: Vec<SpvEvent> = Vec::new();
        let mut seen_txids: HashSet<Hash256> = HashSet::new();
        // P4F-7 (finding 009): the PROVEN merkle position of each
        // buffered event's tx — the within-block sort key.
        let mut pos_of: HashMap<Hash256, u64> = HashMap::new();
        // P4F-7 (finding 009): the proven header times for heights
        // below the store's base (the checkpoint-proven headers' time).
        let mut header_times: Vec<(u64, i64)> = Vec::new();
        let mut queried: HashSet<String> = HashSet::new();
        // P6-X113: payments the earlier passes proved, and when the counter
        // was last shown.
        let mut checked = 0usize;
        let mut nudged: Option<Instant> = None;
        for pass in 0..SCAN_GROWTH_MAX_PASSES {
            // This pass's newly-marked scripthashes, in watch order.
            let fresh: Vec<String> = Self::electrum_scripthashes(&watch)
                .into_iter()
                .map(|(_, sh)| sh)
                .filter(|sh| queried.insert(sh.clone()))
                .collect();
            // P4-G-F11: one pipelined burst per pass — every fresh
            // scripthash's full history on the one connection, replies
            // matched by JSON-RPC id (N serial round trips →
            // ceil(N / window)). Any error or timeout fails the whole
            // exchange; the scan phase falls back to P2P as before.
            let sh_refs: Vec<&str> = fresh.iter().map(String::as_str).collect();
            let mut histories = client
                .scripthash_get_histories(&sh_refs)
                .await
                .map_err(|e| FastRestoreError::from_client("history burst", e))?;
            // P6-X122: the server may be ahead of us (a block arrived
            // while our finality checks ran) — an entry above our tip
            // has no held header and would fail the whole burst. Drop
            // those before it: the resume point below is
            // `server_tip.min(self.tip.height)`, so the normal
            // catch-up reads every block above it anyway. Mempool
            // entries (height <= 0) stay; `prove_many_with` skips them.
            for hist in &mut histories {
                hist.retain(|e| e.height <= self.tip.height as i64);
            }
            // P4F-7 (finding 014): ONE proof burst over every fresh
            // history's mined entries — same proofs, same window —
            // instead of one round trip per paid scripthash.
            let hist_slices: Vec<_> = histories.iter().map(Vec::as_slice).collect();
            let vhs = VerifiedHistory::prove_many_with(
                client,
                &held,
                &anchor,
                &hist_slices,
                // P6-X113: the counter the screens show; and a closing app
                // does not wait out a long burst.
                |done, total| {
                    if rl_spv::scan::scanner::stop_requested() {
                        return Err(rl_electrum::ElectrumError::Stopped);
                    }
                    set_fast_restore_progress(checked + done, checked + total);
                    if progress_nudge_due(&mut nudged, Instant::now()) {
                        nudge_sync_progress();
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|e| FastRestoreError::from_client("prove burst", e))?;
            checked += vhs.iter().map(|vh| vh.entries().len()).sum::<usize>();
            // The burst's last count, shown while the cross-check runs.
            if checked > 0 {
                nudge_sync_progress();
            }
            for vh in &vhs {
                for entry in vh.entries() {
                    if entry.height >= start
                        && entry.height <= self.tip.height
                        && seen_txids.insert(entry.txid)
                    {
                        let tx = RawTx::decode(&mut Decoder::new(&entry.raw_tx)).map_err(|e| {
                            FastRestoreError::Exchange(format!(
                                "tx {}: raw bytes do not decode: {e}",
                                entry.txid.to_display_hex()
                            ))
                        })?;
                        // P6-X162: hash the stored raw bytes ONCE here,
                        // where they are read (same rule as the wire
                        // path) — the events below book through
                        // `on_event`, which now carries this id instead
                        // of re-serialising and re-hashing the tx.
                        let txid = Hash256::of(&entry.raw_tx);
                        // P4F-7 (finding 009): remember the PROVEN
                        // position — the sort below orders same-block
                        // events by it (parents before their spends).
                        pos_of.insert(entry.txid, entry.pos);
                        // Below the store's base there is no stored
                        // header for `note_verified_header_time` to
                        // read; the proven header's time feeds
                        // `Ledger::note_header_times` instead.
                        if entry.height < rl_electrum::HeldHeaders::base(&held) {
                            header_times.push((entry.height, entry.header_time as i64));
                        }
                        events.push(SpvEvent::ScanTx {
                            tx,
                            height: entry.height,
                            block_hash: entry.block_hash,
                            txid,
                        });
                    }
                }
            }
            // Grow the window like the P2P path (spec 13): mark every
            // paid own address, then re-read the watch set.
            let mut paid = HashSet::new();
            // P6-V41a (finding 057 item 2): one set per pass for the
            // membership tests below (was a `Vec::contains` per output).
            let members: HashSet<Hash160> = watch.hash160s.iter().copied().collect();
            for ev in &events {
                if let SpvEvent::ScanTx { tx, .. } = ev {
                    for out in &tx.outputs {
                        // P6-AS7 (C6): asset scripts too.
                        if let Some(h) = Self::payout_hash160(&out.script)
                            && members.contains(&h)
                        {
                            paid.insert(h);
                        }
                    }
                }
            }
            for h in &paid {
                wallet
                    .mark_paid(h)
                    .map_err(|e| FastRestoreError::Exchange(format!("mark_paid: {e}")))?;
            }
            let grown = wallet
                .watch()
                .map_err(|e| FastRestoreError::Exchange(format!("watch: {e}")))?;
            let mut capped = false;
            if watch_gained(&watch, &grown) {
                watch = grown;
                if pass + 1 == SCAN_GROWTH_MAX_PASSES {
                    // P6-F011 (Fable 011, the owner, 11-18): the cap no
                    // longer fails the exchange — every pass proved its
                    // window's full history, so the buffered events are
                    // complete for every window ASKED. Keep them (with a
                    // warning) instead of discarding them all and falling
                    // back to the slow P2P rescan. P6-X69f (X93 review F1):
                    // the last growth was not asked and the steady rounds
                    // never look below the marker, so the caller notes the
                    // growth floor and the re-check covers the range.
                    capped = true;
                    events.push(SpvEvent::ScanWarning {
                        message: format!(
                            "fast restore: wallet watch set still growing after {SCAN_GROWTH_MAX_PASSES} passes — \
                             progress kept, the history is checked again for the new addresses"
                        ),
                    });
                    // Fall through: the events are proven and sorted like
                    // the stable-window return below.
                } else {
                    continue; // wider window, same range
                }
            }
            // Stable window, everything proved: the scan is done. Sort
            // by mined order — height, then the PROVEN merkle position
            // (P4F-7, finding 009): within a block Core orders
            // transactions by exactly this position, parents before
            // their spends. The old (height, txid) key ordered
            // same-block txs arbitrarily, so a spend sorting before its
            // funding tx was applied (and dropped) first, leaving the
            // coin wrongly spendable in the restored ledger.
            let key = |ev: &SpvEvent| match ev {
                // P6-X162: the carried id — no re-hash per sort pass.
                SpvEvent::ScanTx { height, txid, .. } => {
                    (*height, pos_of.get(txid).copied().unwrap_or(u64::MAX))
                }
                _ => (0, u64::MAX),
            };
            events.sort_by_key(|a| key(a));
            header_times.sort();
            header_times.dedup();
            // At or ahead of us: resume at our tip; an accepted lagging
            // server: resume at ITS tip (P4F-6-F1 decision 2).
            let resume = server_tip.min(self.tip.height);
            return Ok((resume, watch, events, header_times, capped));
        }
        Err(FastRestoreError::Exchange("no scan pass completed".into()))
    }

    /// Drive the verified-Electrum fast restore (P4-A1-3 decision 1):
    /// reach a server (in the configured order), prove the watched
    /// scripthashes' histories, and return the events a P2P scan would
    /// have emitted — or one of [`FastRestoreError`]'s classes, which the
    /// scan phase turns into the fallback. The async exchange runs on a
    /// short-lived current-thread runtime (this call site works from a
    /// plain thread; the broadcaster side builds its own runtimes).
    ///
    /// P4F-6 (findings 012+013): the whole exchange — every server
    /// tried — runs under one [`ELECTRUM_EXCHANGE_DEADLINE`] budget (plus
    /// what the proofs earn, P6-X113), and each client's reply reads are
    /// additionally bounded by the remaining time (plus a 20 s per-reply
    /// timeout, [`ELECTRUM_FAST_READ_TIMEOUT`]). No failure class aborts the
    /// restore: unreachable, tip disagreement, exchange and unproven
    /// errors all move on to the next server, and only when every
    /// server has failed is the last error returned (named "the
    /// deadline" when the budget ran out).
    fn electrum_fast_restore(
        &mut self,
        wallet: &impl WalletWatch,
        initial_watch: &WatchSet,
        start: u64,
    ) -> Result<(u64, WatchSet, Vec<SpvEvent>, bool), FastRestoreError> {
        let cfg = self
            .electrum
            .clone()
            .ok_or_else(|| FastRestoreError::Unreachable("electrum fast path disabled".into()))?;
        if cfg.servers.is_empty() {
            return Err(FastRestoreError::Unreachable(
                "no electrum servers configured".into(),
            ));
        }
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| FastRestoreError::Exchange(format!("tokio runtime: {e}")))?;
        rt.block_on(async {
            // One deadline for the whole exchange (P4F-6, finding 012):
            // the budget is shared by every server tried, and each
            // client's reply reads are shortened by the remaining time —
            // neither a stalled socket nor a trickling server can hold
            // the restore out the per-reply timeout per request.
            // P6-X113: the proofs a server answers move it on; `deadline`
            // follows the client's after each exchange, so the next
            // server and the cross-check run on the moved one.
            let base = self.electrum_exchange_base;
            let mut deadline = Instant::now() + base;
            let deadline_err = || {
                FastRestoreError::TooSlow(format!(
                    "electrum exchange deadline ({base:?} and {:?} per proof reply) exceeded: a server was too slow or trickled",
                    rl_electrum::PROOF_REPLY_CREDIT
                ))
            };
            let mut last_error: Option<FastRestoreError> = None;
            // P6-X63b: the connect budget, shared by every server until
            // one has connected (then the exchange deadline alone rules).
            let connect_deadline = Instant::now() + ELECTRUM_CONNECT_BUDGET;
            let mut connected_once = false;
            for (idx, server) in cfg.servers.iter().enumerate() {
                // P6-X113: the app is closing: no further server.
                if rl_spv::scan::scanner::stop_requested() {
                    break;
                }
                if Instant::now() >= deadline {
                    last_error = Some(FastRestoreError::after(last_error, deadline_err()));
                    break;
                }
                let connect_left = connect_deadline.saturating_duration_since(Instant::now());
                if !connected_once && connect_left.is_zero() {
                    last_error = Some(FastRestoreError::Unreachable(format!(
                        "no server connected within {ELECTRUM_CONNECT_BUDGET:?}"
                    )));
                    break;
                }
                let endpoint = match Self::electrum_endpoint(server, cfg.socks5.as_deref()) {
                    Some(e) => e,
                    None => {
                        // P6-X63b: after a server connected, its failure
                        // (a mid-exchange one, today's rule) stays the
                        // reported error: "unreachable" is only for no
                        // reach at all (the GUI's plain fallback line).
                        if !connected_once {
                            last_error = Some(FastRestoreError::Unreachable(
                                format!("{server}: not a host:port"),
                            ));
                        }
                        continue;
                    }
                };
                // P6-V31: a refused TLS key is an unreachable server.
                // P6-X63b: before the first connect, the attempt gets a
                // fair share of what is left of the shared connect budget:
                // what is left, split over this server and the untried
                // ones after it (review C1). One silent server (SYNs
                // dropped, a hung TLS handshake) then cannot spend the
                // whole budget and leave the next server untried. A
                // server that fails fast leaves its share to the rest;
                // the last one gets all that is left.
                let untried = u32::try_from(cfg.servers.len() - idx)
                    .unwrap_or(u32::MAX)
                    .max(1);
                let connect_share = connect_left / untried;
                let connect =
                    ElectrumClient::connect_pinned(&endpoint, self.electrum_pins.as_ref());
                let attempt = if connected_once {
                    Ok(connect.await)
                } else {
                    tokio::time::timeout(connect_share, connect).await
                };
                let mut client = match attempt {
                    Ok(Ok(c)) => {
                        connected_once = true;
                        c
                    }
                    Ok(Err(e)) => {
                        self.note_cert_refusal(&e);
                        if !connected_once {
                            last_error = Some(FastRestoreError::Unreachable(format!(
                                "{server}: {e}"
                            )));
                        }
                        continue;
                    }
                    Err(_elapsed) => {
                        last_error = Some(FastRestoreError::Unreachable(format!(
                            "{server}: no connection within its {connect_share:?} share of the {ELECTRUM_CONNECT_BUDGET:?} connect budget"
                        )));
                        continue;
                    }
                }
                .with_read_timeout(ELECTRUM_FAST_READ_TIMEOUT)
                .with_read_deadline(deadline);
                // P6-X113: each server's proofs are counted from 0.
                set_fast_restore_progress(0, 0);
                let outcome = self
                    .electrum_exchange_one(&mut client, wallet, initial_watch, start)
                    .await;
                // P6-X113: with the time this server's proofs earned.
                deadline = client.read_deadline().unwrap_or(deadline);
                match outcome {
                    Ok(r) => {
                        // P4F-7 (finding 010, layer 1): cross-check
                        // completeness with the OTHER curated server.
                        // The proofs cover what this server ASSERTS;
                        // this covers what it OMITs (a withheld spend
                        // would otherwise inflate the restored balance
                        // for good — nothing P2P ever re-scans it).
                        let others: Vec<&String> = cfg
                            .servers
                            .iter()
                            .enumerate()
                            .filter(|(j, _)| *j != idx)
                            .map(|(_, s)| s)
                            .collect();
                        match self
                            .cross_check_completeness(&cfg, &mut client, &others, &r.1, deadline)
                            .await
                        {
                            Ok(CrossCheck::Agree) => {}
                            Ok(CrossCheck::NotChecked) => {
                                // Kept, with the warning (the finding's
                                // "completeness not cross-checked").
                                self.emit(Event::Warning(CoreWarning::Message(
                                    "electrum fast restore: completeness not cross-checked (no second server reachable) — the restore is kept".into(),
                                )));
                            }
                            Err(detail) => {
                                // Disagreement: discard this restore.
                                // The failover order is unchanged — the
                                // next server is tried, and when every
                                // server has failed the scan phase warns
                                // `ElectrumDisagreement` and the P2P
                                // fallback runs.
                                let e = FastRestoreError::Disagreed(detail);
                                eprintln!("{}", e.log_line(server));
                                last_error = Some(e);
                                continue;
                            }
                        }
                        // P4F-7 (finding 009): record the proven header
                        // times below the store base before the events
                        // are applied (they feed the futures trigger).
                        self.note_proven_header_times(&r.3)
                            .map_err(|e| {
                                let e = FastRestoreError::Exchange(format!(
                                    "note proven header times: {e}"
                                ));
                                eprintln!("{}", e.log_line(server));
                                e
                            })?;
                        return Ok((r.0, r.1, r.2, r.4));
                    }
                    // P4F-6 (finding 013): no failure class abandons the
                    // restore — the next server is tried, and only when
                    // every server has failed is the last error
                    // returned. (Buffered events are discarded on any
                    // failure, so nothing unproven is kept.)
                    Err(e) => {
                        // P6-X113: past the deadline the reason is the time,
                        // unless the server contradicted us in it.
                        let e = if Instant::now() >= deadline {
                            FastRestoreError::after(Some(e), deadline_err())
                        } else {
                            e
                        };
                        if !rl_spv::scan::scanner::stop_requested() {
                            eprintln!("{}", e.log_line(server));
                        }
                        last_error = Some(FastRestoreError::after(last_error, e));
                    }
                }
            }
            match last_error {
                Some(e) => Err(e),
                None => Err(FastRestoreError::Unreachable("no servers tried".into())),
            }
        })
    }

    /// P4F-7 (finding 010, layer 1): cross-check COMPLETENESS with the
    /// other curated server. The proofs cover what a server ASSERTS;
    /// this covers what it OMITs: one pipelined
    /// `blockchain.scripthash.subscribe` burst per side — the primary
    /// on its live connection, then each other server on a fresh
    /// connection — and the status hashes compared per queried
    /// scripthash. A status that differs, or is neither a hash nor
    /// null (an empty history), is an `Err` with the difference: the
    /// caller turns it into the `ElectrumDisagreement` fallback. When
    /// no other server can be checked at all, [`CrossCheck::NotChecked`]
    /// — the restore is kept with a warning; silently omitting now
    /// needs both servers to collude (or the attacker to sit on both
    /// paths). The proof rules and the single-server fallback order are
    /// untouched.
    ///
    /// A peer whose tip lags ours (an accepted 1-2 block lag) can fail
    /// the cross-check against a fresh peer — its missing entries make
    /// the status differ — so both restores are discarded and the P2P
    /// fallback runs; the end state is safe and the window is narrow
    /// (P4F-6-R finding 2: documented and accepted).
    async fn cross_check_completeness(
        &self,
        cfg: &ElectrumConfig,
        primary: &mut ElectrumClient,
        other_servers: &[&String],
        watch: &WatchSet,
        deadline: Instant,
    ) -> Result<CrossCheck, String> {
        // Every queried scripthash: the final watch set's, in order
        // (each pass re-asks only the newly marked ones, so the union
        // over the passes is exactly this set).
        let shs: Vec<String> = Self::electrum_scripthashes(watch)
            .into_iter()
            .map(|(_, sh)| sh)
            .collect();
        if shs.is_empty() {
            return Ok(CrossCheck::Agree);
        }
        // Single-server configuration: there is nothing to compare
        // against — the restore is kept with the "completeness not
        // cross-checked" warning (decision 3). No extra burst is sent.
        if other_servers.is_empty() {
            return Ok(CrossCheck::NotChecked);
        }
        let reqs: Vec<(&str, Value)> = shs
            .iter()
            .map(|sh| ("blockchain.scripthash.subscribe", json!([sh])))
            .collect();

        // P6-X113: an exchange that ended late leaves the check its time.
        primary.set_read_deadline(deadline.max(Instant::now() + ELECTRUM_CROSS_READ_TIMEOUT));
        // The primary's own statuses, on its live connection (one
        // burst). A transport failure here is a check that could not
        // run, not a disagreement — the exchange already proved
        // everything the primary served.
        let primary_results = match primary.request_many(&reqs).await {
            Ok(results) => results,
            Err(_) => return Ok(CrossCheck::NotChecked),
        };
        if primary_results
            .iter()
            .any(|v| matches!(cross_status(v), CrossStatus::Malformed))
        {
            return Err("the primary server's subscribe burst carried a malformed status".into());
        }
        let primary_status: Vec<CrossStatus> = primary_results.iter().map(cross_status).collect();

        // P6-X113: and the other servers theirs.
        let deadline = deadline.max(Instant::now() + ELECTRUM_CROSS_READ_TIMEOUT);
        let mut any_checked = false;
        for other in other_servers {
            if Instant::now() >= deadline {
                break; // budget spent: the rest cannot be checked
            }
            let Some(endpoint) = Self::electrum_endpoint(other, cfg.socks5.as_deref()) else {
                continue; // not a host:port — unreachable
            };
            let mut client = match ElectrumClient::connect_pinned(
                &endpoint,
                self.electrum_pins.as_ref(),
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    // Unreachable, or its TLS key refused (P6-V31) —
                    // try the next.
                    self.note_cert_refusal(&e);
                    continue;
                }
            }
            .with_read_timeout(ELECTRUM_CROSS_READ_TIMEOUT)
            .with_read_deadline(deadline);
            let results = match client.request_many(&reqs).await {
                Ok(r) => r,
                // Hung or dead mid-burst: this server could not be
                // checked (the read timeout / deadline bounds it).
                Err(_) => continue,
            };
            for (sh, (p, o)) in shs
                .iter()
                .zip(primary_status.iter().zip(results.iter().map(cross_status)))
            {
                match (p, o) {
                    (CrossStatus::Empty, CrossStatus::Empty) => {} // both empty
                    (CrossStatus::Hash(a), CrossStatus::Hash(b)) if a.eq_ignore_ascii_case(b) => {}
                    (CrossStatus::Malformed, _) => {
                        return Err(format!(
                            "scripthash {sh} status from {other} is malformed (neither a status hash nor null)"
                        ));
                    }
                    (pa, ob) => {
                        return Err(format!(
                            "scripthash {sh} status differs: primary reports {pa:?}, {other} reports {ob:?}"
                        ));
                    }
                }
            }
            any_checked = true;
        }
        if any_checked {
            Ok(CrossCheck::Agree)
        } else {
            Ok(CrossCheck::NotChecked)
        }
    }

    /// Record the proven header times for heights BELOW the header
    /// store's base (P4F-7, finding 009): [`Self::note_verified_header_time`]
    /// reads the stored header at the height and no-ops below the base,
    /// so without this a restored time-locked future from an old height
    /// would fall back to the wall clock. The times come from the
    /// checkpoint-proven (or held) headers of the proven entries —
    /// already verified — so they are handed to
    /// [`Ledger::note_header_times`] directly. No-op without a ledger;
    /// a ledger error propagates (a corrupt DB fails the next ledger
    /// apply anyway — failing loudly is the safe direction).
    fn note_proven_header_times(&mut self, times: &[(u64, i64)]) -> Result<(), CoreError> {
        if times.is_empty() {
            return Ok(());
        }
        let Some(l) = self.ledger.as_mut() else {
            return Ok(());
        };
        l.note_header_times(times).map_err(map_ledger)
    }

    // -- steady state --------------------------------------------------------

    /// P4F-5 decision 1: the sync-side asset-metadata resolution step.
    /// Every held asset id (a selectable UTXO carrying an asset id — the
    /// same source `queries::assets` reads) without a `Verified` cache
    /// row goes through [`crate::asset_meta::resolve`]: the ladder's
    /// Electrum rung, client to the configured servers (SOCKS5 honoured
    /// exactly as fast restore does), our held headers and the chain's
    /// checkpoint anchor. A tx with no caller-known height derives it
    /// from its own first output; the merkle proof binds it. A failure
    /// is one plain `Warning` per asset per session (no `Debug` dump —
    /// Fable 024), never an exit; an asset is retried at most every
    /// [`ASSET_RESOLVE_RETRY_SECS`]. Electrum off → nothing contacts
    /// Electrum, nothing resolves. Returns the ids that gained a
    /// `Verified` row on THIS call.
    pub fn resolve_held_assets(&mut self) -> u32 {
        let Some(cfg) = self.electrum.clone() else {
            return 0;
        };
        if cfg.servers.is_empty() {
            return 0;
        }
        let Some(ledger) = self.ledger.as_ref() else {
            return 0;
        };
        let utxos = match ledger.selectable_utxos() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("spv: asset resolve: selectable utxos read failed ({e})");
                return 0;
            }
        };
        let ids: BTreeSet<String> = utxos
            .iter()
            .filter(|u| u.is_asset())
            .filter_map(|u| u.asset_id.clone())
            .collect();
        if ids.is_empty() {
            return 0;
        }
        // The resolver's cache is the wallet database (the `asset_meta`
        // table, migration 4).
        let Some(db_path) = self
            .wallet_db
            .clone()
            .or_else(|| self.ledger.as_ref().map(|l| l.db().path().to_path_buf()))
        else {
            return 0;
        };
        let db = match open_wallet_db(&db_path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("spv: asset resolve: wallet db open failed ({e})");
                return 0;
            }
        };
        let now = (self.clock)();
        let pending: Vec<String> = ids
            .iter()
            .filter(|id| match crate::asset_meta::cache_get(db.conn(), id) {
                Ok(Some(row)) => row.source != MetaSource::Verified,
                Ok(None) => true,
                Err(e) => {
                    eprintln!("spv: asset resolve: cache read failed for {id} ({e})");
                    true
                }
            })
            // Decision 1: retry an asset at most every 10 minutes.
            .filter(|id| {
                self.asset_resolve_last
                    .get(id.as_str())
                    .is_none_or(|t| now.saturating_sub(*t) >= ASSET_RESOLVE_RETRY_SECS)
            })
            .cloned()
            .collect();
        if pending.is_empty() {
            return 0;
        }
        for id in &pending {
            self.asset_resolve_last.insert(id.clone(), now);
        }
        let Some(chain_dir) = self.chain_dir.clone() else {
            return 0;
        };
        // P4F-15 (finding 031): the resolve exchange owns its store
        // across the runtime's block_on — a taken handle from the
        // round's shared pool.
        let store = match rl_spv::live::shared_store::SharedStore::for_dir(&chain_dir).take_store()
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("spv: asset resolve: header store open failed ({e})");
                return 0;
            }
        };
        let held = StoreHeldHeaders {
            store: std::sync::Mutex::new(store),
        };
        let Some(anchor) = Self::electrum_anchor(self.chain) else {
            return 0;
        };
        let runtime = match Builder::new_current_thread().enable_all().build() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("spv: asset resolve: runtime build failed ({e})");
                return 0;
            }
        };
        let (resolved, failed) = runtime.block_on(async {
            let mut resolved = 0u32;
            let mut failed: Vec<String> = Vec::new();
            for server in &cfg.servers {
                let Some(endpoint) = Self::electrum_endpoint(server, cfg.socks5.as_deref()) else {
                    continue;
                };
                let mut client =
                    match ElectrumClient::connect_pinned(&endpoint, self.electrum_pins.as_ref())
                        .await
                    {
                        Ok(c) => c.with_read_timeout(Duration::from_secs(30)),
                        Err(e) => {
                            self.note_cert_refusal(&e); // P6-V31: as unreachable
                            continue;
                        }
                    };
                // The first reachable server answers every id (the
                // fast-restore policy); the others are fallbacks.
                for id in &pending {
                    let row = crate::asset_meta::resolve(
                        db.conn(),
                        Some(&mut client),
                        Some(&held),
                        &anchor,
                        None,
                        None,
                        id,
                    )
                    .await;
                    match &row {
                        Ok(res) if res.meta.source == MetaSource::Verified => resolved += 1,
                        _ => failed.push(id.clone()),
                    }
                }
                break;
            }
            (resolved, failed)
        });
        if resolved > 0 {
            self.assets_resolved = self.assets_resolved.saturating_add(resolved);
        }
        // Fable 024: one plain sentence per asset per session — no
        // `Debug` dump (the old text carried a `Resolution { meta:
        // CachedMeta { … } }` dump into every toast). The per-asset
        // 10-minute throttle above still bounds the retries the
        // sentence promises.
        for id in &failed {
            if self.asset_warned_once.insert(id.clone()) {
                let short: String = id.chars().take(8).collect();
                self.emit(Event::Warning(CoreWarning::Message(format!(
                    "Could not verify metadata for asset {short}… — will retry"
                ))));
            }
        }
        resolved
    }

    /// One steady-state pump: drain the side's new facts and apply them
    /// exactly as the startup phases do (P4-A4-1: no new paths into the
    /// ledger — the side returns [`SpvEvent`]s, each goes through
    /// [`Self::on_event`]).
    ///
    /// A followed fork — the side's `Reorg` before its new `Tip`, a tip
    /// that moved below the previous one, or a longer replacement branch
    /// the `Tip`'s ancestry walk detected (Fable F18) — caps the
    /// persisted `scanned_height` at the fork, as the startup Headers
    /// phase does (P3-B4-10): the invalidated range is re-scanned on the
    /// next scan instead of staying booked above the fork.
    ///
    /// P4F-13 (Fable F017): a delivered tx paying an own address marks
    /// it used (`WalletWatch::mark_paid`), so the wallet's gap window
    /// grows; the grown set is handed to the side (`extend_watch` — its
    /// next scan session rebuilds the bloom) and the round's range is
    /// re-scanned with it, pass by pass, until the window stops growing
    /// (bounded by `SCAN_GROWTH_MAX_PASSES`, the startup scan's cap).
    ///
    /// P4F-5 decision 1: the steady round re-runs the asset-metadata
    /// resolution step (throttled per asset inside).
    pub fn pump(&mut self, wallet: &impl WalletWatch) -> Result<(), CoreError> {
        let res = self.pump_body(wallet);
        if res.is_err() {
            // P6-X156-f1 (S8-7 review, finding M): every way a round ends
            // sends the owed balance first, an error exit too. The driver
            // warns and runs the next round; without this the
            // `BalanceChanged` stream froze for a round after an error. A
            // failed settle keeps the flag for the next settlement point.
            let _ = self.settle_owed_balances();
        }
        res
    }

    /// The body of [`Self::pump`] (P6-X156-f1: one wrapper settles the owed
    /// balance on every error exit).
    fn pump_body(&mut self, wallet: &impl WalletWatch) -> Result<(), CoreError> {
        // P5-FX-017b (Fable 017 D2): while the best-effort finality chain
        // is down, this round retries it BEFORE the side's events run — a
        // recovery in this round applies first, so a lock the side
        // delivers here is honoured against the resumed ChainLock state.
        // A failed retry is silent (the outage warned once); only a ledger
        // error on the recovery path fails the round.
        // P5-FX-017c-F1: the retry runs only when the driver's shared
        // pacer says the "finality" phase is due — a finality outage no
        // longer burns an SML fetch (with new connections) every pump
        // round; it backs off 5 s → 2 min like a failing startup phase
        // and reports through `SyncProgress`. Standalone runtimes (no
        // pacing) keep the legacy every-round retry.
        if self.finality_down {
            let due = match &self.pacing {
                Some(p) => p
                    .pacer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .due(FINALITY_PACER_KEY, p.clock.now()),
                None => true,
            };
            if due {
                self.retry_finality()?;
            }
        }
        let prev_tip = self.tip.height;
        self.round_prev_tip = Some(prev_tip);
        // P6-X52a: a round that ended early left this set.
        self.appear_round = false;
        // P6-F012 (finding 012): the round's header pass (the live side's
        // step 1) re-resolves the side's PERSISTENT cover target — the
        // atomic the startup phases set is never cleared by a landed
        // extension. After a restore + post-scan prune the deep
        // birthday's cover still stands, so without this refresh the
        // first steady round re-fetches the headers the prune just
        // dropped (the store's base sits above the resolved cover again).
        // Refresh the cover to the wallet's current need BEFORE the pass
        // — the resume point (`scanned_height + 1`, past the tip: the
        // pass then extends nothing) or a later DEEPER birthday's
        // checkpoint (the pass extends down to it) — so the cover
        // follows the wallet instead of freezing at whatever it was
        // last asked for.
        self.round_cover = self.cover_height();
        if let Some(cover) = self.round_cover {
            self.side.cover_from(cover);
        }
        // P6-X03 (finding 213): a fork rewind the last round could not
        // write is retried before the side runs. While it fails the round
        // stops here (nothing is scanned, no marker moves); once it is on
        // disk this round re-scans from the fork like the round that found
        // it. P6-X15: a growth rollback the last round could not write
        // waits here the same way; its re-scan from the floor runs with the
        // grown set, which that round already handed to the side.
        let mut fork_at: Option<u64> = None;
        if let Some(f) = self.pending_rewind {
            self.rewind_scanned_height(f)?;
            fork_at = Some(f);
        }
        // P6-X19: a growth floor the last round could not write, then the
        // re-check a set floor owes (a pass cut after a batch grew the
        // window) — before the side scans on from the marker. A pause or
        // headers still to be fetched leave it for a later round.
        if let Some(f) = self.pending_growth_floor {
            self.note_growth_floor(f)?;
        }
        // P6-X50 (a4 fix-check, GPT F3): a re-check whose scan failed (too
        // few scan peers, a stall) leaves the floor set like a held one; its
        // error is returned at the round's end, AFTER the side's header
        // pass, the head events and the scan step — a floor no longer
        // freezes the tip and the mempool while the scan peers are away.
        // Every other re-check error still stops the round here.
        let recheck = self.recheck_grown_range(wallet)?;
        // P6-X34: a re-check held below the stored headers names its start
        // for the round's coverage gate below.
        let recheck_from = match &recheck {
            Recheck::Uncovered(from) => Some(*from),
            _ => None,
        };
        // P6-X45b (X52a review C2; the owner, 11-26 17:46): a re-check that
        // waits for Resume on covered ground does not end an "incomplete"
        // state that stands. It ends in the round whose re-check has run.
        let recheck_paused = matches!(recheck, Recheck::Paused) && self.pump_uncovered;
        // P6-X69: nothing was owed (or the re-check finished), so a floor
        // this round stores is checked at the round's end.
        let recheck_done = matches!(recheck, Recheck::Done);
        let recheck_failed = match recheck {
            Recheck::ScanFailed(e) => Some(e),
            _ => None,
        };
        // P4F-13 (Fable F017): the round's scan floor, captured BEFORE
        // the side runs and before this round's batches move the resume
        // point (P6-X03: the runtime writes it, with each batch's events)
        // — a read after the round would miss the range this very round
        // scanned. An empty watch never pays an own address, so a wallet
        // with none skips the db read entirely.
        let round_start = (!self.watch().is_empty()).then(|| self.scan_start());
        // P6-X34: the steady round's coverage gate. A resume point (or a
        // growth re-check floor) below the header store's base — a wallet
        // file on a machine whose store starts later — is not scanned:
        // the side refuses such a start. Say so, and ask for the headers.
        let recheck_held = recheck_from.is_some_and(|from| self.hold_uncovered(from));
        let start_held = round_start.is_some_and(|start| self.hold_uncovered(start));
        let mut paid: Vec<Hash160> = Vec::new();
        // P6-X80: whether this round's mempool step looks with a watch.
        let watched_round = !self.watch().is_empty();
        let round = self.side.pump_round();
        let mempool_looked = watched_round && !round.mempool_skipped;
        // P6-X52a (X34 review A-C2): the hold is kept only while the start
        // is still uncovered AFTER the side's round. The live side runs its
        // header pass before its scan step, so in the round where the
        // extension lands the start is covered by the time it scans, and
        // its batches come from the real start: book them now. Dropping
        // them made the next round scan the whole range a second time.
        let start_held = start_held && round_start.is_some_and(|s| !self.side.covers(s));
        let mut round_uncovered = recheck_held || start_held || recheck_paused;
        // P6-X52a (X34 review A-C3): see `appear_round`. A wallet that
        // cannot be read here changes nothing: the appear step below reads
        // it again, after the head events, and returns the error.
        self.appear_round = self.watch().is_empty() && wallet.watch().is_ok_and(|w| !w.is_empty());
        // P6-X27 (a4F F5, a4G F2): a fork the side noted (this round's, or
        // one an earlier round or process followed and never booked) is
        // booked before the head events, so its `Reorg` still precedes any
        // `Tip`; a head `Reorg` at the same height then changes no rows. The
        // note is cleared after the rewind below.
        let followed = self.followed_fork()?;
        if let Some(k) = followed {
            fork_at = Some(fork_at.map_or(k, |f| f.min(k)));
            self.on_event(SpvEvent::Reorg { fork_height: k })?;
        }
        // Step 1's events (`Reorg`, `Tip`), one by one.
        for ev in round.head {
            if let SpvEvent::Reorg { fork_height } = &ev {
                fork_at = Some(fork_at.map_or(*fork_height, |f| f.min(*fork_height)));
            }
            let floor = Self::round_floor(round_start, min_height(fork_at, self.reorg_fork));
            self.apply_round_event(wallet, ev, &mut paid, floor)?;
        }
        // Fable F18: the walk's detection fires inside `on_event`, after
        // the explicit-`Reorg` capture above — fold the two together.
        if let Some(f) = self.reorg_fork.take() {
            fork_at = Some(fork_at.map_or(f, |g| g.min(f)));
        }
        // P6-X03 (finding 213): the rewind goes to disk BEFORE any of this
        // round's scan batches is stored. A failed rewind stops the round
        // with a typed error (the old code logged it and carried on, which
        // left the marker above the fork). A tip that moved back without a
        // fork point caps at the new tip, as before.
        let lowered = fork_at.is_none() && self.tip.height < prev_tip;
        if let Some(f) = fork_at {
            self.rewind_scanned_height(f)?;
            if followed.is_some() {
                self.ack_followed_fork()?;
            }
        } else if lowered {
            self.rewind_scanned_height(self.tip.height)?;
        }
        // The side's scan step ran from the pre-rewind point, so in a
        // rewound round its batches are stored WITHOUT their marker: the
        // capped value stays until the fork rescan below has stored its
        // deliveries (P6-G02).
        let hold_marker = fork_at.is_some() || lowered;
        // Step 2's batches (P6-X03, finding 213): each batch's events and
        // its resume marker commit in ONE transaction — the same call the
        // startup and growth batch loops use. A process death, an app close
        // or a booking error before the commit leaves the previous marker,
        // and the next round's scan starts there and re-delivers the batch
        // (the ledger upserts by txid — no double-apply).
        let mut moved_to: Option<u64> = None;
        // P6-X69: step 2's withheld entries and its uncapped frontier.
        let mut step_withheld: Vec<(Hash256, u64)> = Vec::new();
        let mut step_scanned = 0u64;
        for batch in round.scan {
            // P6-X34: the round's own start was held, so a batch the side
            // scanned anyway is not booked and moves no marker. The live
            // side scans nothing from a start below its base; a side that
            // raised the start instead would hand back the tip as scanned
            // over blocks it never read. (P6-X52a: a store extended in
            // this very round released the hold above.)
            if start_held {
                continue;
            }
            step_scanned = step_scanned.max(batch.scanned);
            step_withheld.extend(batch.withheld.iter().cloned());
            // P6-X27 (a4F F6): a quiet round's empty batch at the stored
            // marker has nothing to write.
            if batch.events.is_empty() && round_start == Some(batch.resume.saturating_add(1)) {
                continue;
            }
            // P5-A0-F3: persist the batch's payee rows BEFORE it is booked
            // — a restored wallet's gap-window payee has no `addresses`
            // row until `mark_paid` writes one. `paid` keeps accumulating
            // for the growth block (a re-mark there is idempotent).
            let before = paid.len();
            for ev in &batch.events {
                self.collect_paid(ev, &mut paid);
            }
            // P6-X19: this batch's payees grew the window. The growth
            // block below rolls the marker back to the round's floor and
            // re-scans, but only after every batch of the round is stored:
            // the floor goes to disk BEFORE this batch moves the marker
            // (with the growing mark itself: X19-R finding 3), so a round
            // cut in between is re-checked by the next one.
            let floor = Self::round_floor(round_start, fork_at);
            self.mark_payees(wallet, &paid[before..], floor)?;
            // P6-X69e (X69 review C3): and for a coin this batch books: the
            // round's end is the first to see that gain.
            if let Some(f) = floor {
                self.note_new_coin(&batch.events, f)?;
            }
            let marker = (!hold_marker).then_some(batch.resume);
            self.apply_scan_batch_with_marker(&batch.events, marker)?;
            moved_to = marker.or(moved_to);
        }
        // P6-X69 (fault 3): settle step 2's withheld entries from their
        // verified full blocks, as the startup scan does, and raise the
        // marker past the settled ones. Before, nothing on this path ever
        // resolved them: one bloom false positive no peer delivered kept
        // the marker below its height and every round (and every start)
        // scanned again from there. Not in a rewound round (its batches
        // moved no marker) and not for a held start.
        if !hold_marker && !step_withheld.is_empty() {
            let floor = Self::round_floor(round_start, fork_at);
            self.resolve_withheld(wallet, &mut step_withheld, floor)?;
            let raised = match lowest_withheld(&step_withheld) {
                Some(h) => step_scanned.min(h.saturating_sub(1)),
                None => step_scanned,
            };
            let stored = moved_to.or(round_start.map(|r| r.saturating_sub(1)));
            if stored.is_some_and(|m| raised > m) {
                self.persist_scanned_height(raised);
                moved_to = Some(raised);
            }
        }
        // P6-X52a (X34 review L-C5): see `scan_sync_owed`. P6-X69: also
        // whenever the marker is still below the tip.
        // Review r1 C6: noted here, said at the round's end.
        if let Some(marker) = moved_to
            && (self.scan_sync_owed || marker < self.tip.height)
        {
            self.steady_owed_at_round_end = true;
        }
        // Step 3's events (the mempool step), one by one. X19-R finding 1:
        // step 2 has moved the marker to the tip by now, so a payee that
        // grows the window here stores the round's floor with its mark —
        // every exit before the growth block's rollback leaves it.
        for ev in round.tail {
            let floor = Self::round_floor(round_start, min_height(fork_at, self.reorg_fork));
            self.apply_round_event(wallet, ev, &mut paid, floor)?;
        }
        // P6-X80 (X45b-d1 review C2): the reloaded sends have had their
        // mempool look (a send peers still relay was marked seen above).
        if mempool_looked {
            self.mempool_look_owed = false;
        }
        // A fork a later event's walk detected (none of the side's step 2/3
        // events carries a tip — defensive): rewind before the rescan.
        if let Some(f) = self.reorg_fork.take() {
            self.rewind_scanned_height(f)?;
            fork_at = Some(fork_at.map_or(f, |g| g.min(f)));
        }
        // P4F-13 (Fable F017): the range a growth rescan must re-cover —
        // the round's range, widened down to the fork point when a fork
        // landed this round (its rescan below ran with the pre-growth
        // window).
        let rescan_start = match (fork_at, round_start) {
            (Some(f), Some(r)) => Some(r.min(f.saturating_add(1))),
            (Some(f), None) => Some(f.saturating_add(1)),
            (None, r) => r,
        };
        // P5-A0-F2: a wallet that APPEARED since this runtime's startup
        // scan (created mid-run, or restored after a restart onto this
        // dir) was never handed to the scan side — step 2/3 run on the
        // side's last watch, still empty, so nothing would ever scan it.
        // Feed the growth path below a floor to rescan from (the startup
        // scan's own floor) so the appeared set gets the same one-shot
        // multi-pass treatment as a paying growth. `paid` is necessarily
        // empty here: a delivered payment is collected against the
        // current watch, and a wallet that never extended the side has an
        // empty one. The appeared wallet's ledger + settings db are
        // attached first (the runtime's copies date from `ensure_spv`,
        // when no wallet existed yet).
        let appeared =
            self.watch().is_empty() && !wallet.watch().map_err(Self::map_side)?.is_empty();
        if appeared {
            self.attach_appeared_wallet()?;
        } else if self.attach_failing && self.watch().is_empty() {
            // P6-X65: the wallet that could not be attached has no watch
            // any more (it is gone): nothing is failing.
            self.attach_landed();
        }
        let appear_start = appeared.then(|| self.scan_start());
        // P6-X34: the coverage gate of the startup scan (Fable 016, D3),
        // for a wallet that appeared mid-run. A restore or import made
        // while the app runs (the GUI's normal order: the header store is
        // warm before the wallet exists) lands HERE, not in the startup
        // scan, and its start — the birthday, or 1 for a full-history
        // import — may sit far below the store's base. The scan must not
        // run until the store covers it: ask the side for the wallet's
        // cover (its next header pass extends the store down), report
        // `uncovered_below` (the pill and the CLI line then say
        // "incomplete: history below N not scanned yet"; nothing reports
        // synced) and leave the wallet un-adopted — no watch on the side,
        // no resume marker — so the next round comes back here. Before
        // this gate the side clamped the start up to its base and every
        // payment below it was lost without a word.
        let appear_start = match appear_start {
            Some(start) if self.hold_uncovered(start) => {
                round_uncovered = true;
                None
            }
            other => other,
        };
        if self.pump_uncovered && !round_uncovered {
            // The store covers every start this round asked about (or the
            // wallet is gone): the incomplete state the gate set is over.
            self.pump_uncovered = false;
            self.uncovered_below = None;
            self.uncovered_top = 0;
            // Review C2: say so now. A wallet held for its resume point or
            // its re-check floor gets no other `Sync` until the next block
            // (the side's scan batches emit none), and the cached snapshot
            // and Home's pill would read "incomplete" until then.
            let tip = self.tip.height;
            let next = match appear_start {
                Some(start) => Some(start),
                None if !self.watch().is_empty() => Some(self.scan_start()),
                None => None,
            };
            match next {
                Some(start) if start <= tip => {
                    // P6-X52a: an appeared wallet's scan follows below and
                    // reports its own batches; a wallet whose scan step
                    // fell short is owed a Sync when it catches up.
                    self.scan_sync_owed = appear_start.is_none();
                    self.emit_sync(SyncPhase::Scanning, start.saturating_sub(1), tip, None);
                }
                _ => self.emit_steady(tip),
            }
        }
        let rescan_start = match (rescan_start, appear_start) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (x, y) => x.or(y),
        };
        if let Some(f) = fork_at {
            // P4-A4-F2: the fork landed in step 1, but the side's scan
            // step already ran from the pre-cap point inside the same
            // `side.pump_round()` call — the resume point is capped (above,
            // P6-X03) and the gap is closed in this round (see the doc
            // above). An empty watch set means step 2 itself ran no scan —
            // nothing to rescan.
            let watch = self.watch().clone();
            // P6-X27 (a4F F3): from the marker read after the rewind —
            // below the fork when it lagged (a withheld payment, a step
            // 2 that stopped early) — never above the fork.
            // P6-X34: and never from below the stored headers. Such a
            // rescan is held like every other scan of the round (the
            // rewound marker stays, so the next round comes back to it):
            // a side that raised the start to its base would report the
            // tip as scanned and the marker would pass the blocks between.
            // The gate measures against the tip from before this round's
            // `Reorg` (see `hold_uncovered_under`).
            let from = (!watch.is_empty()).then(|| self.scan_start().min(f.saturating_add(1)));
            let top = prev_tip.max(self.tip.height);
            if let Some(from) = from.filter(|&s| !self.hold_uncovered_under(s, top)) {
                match self.side.scan(&watch, from) {
                    Ok(ph) => {
                        // The same resume persistence as the side's scan
                        // step: below the lowest withheld height when a
                        // payment was withheld, at the scanned tip
                        // otherwise.
                        let resume = match ph.withheld.iter().map(|(_, h)| *h).min() {
                            Some(h) => ph.scanned.min(h.saturating_sub(1)),
                            None => ph.scanned,
                        };
                        // P5-A0-F3: same mark-before-book order as the
                        // round's step-1 loop — a fork-rescan delivery is
                        // the first sight of its payee row, not a re-cover.
                        let before = paid.len();
                        for ev in &ph.events {
                            self.collect_paid(ev, &mut paid);
                        }
                        // X19-R finding 1: the persist below moves the
                        // marker before the growth block's rollback — a
                        // growing payee stores the floor first.
                        let floor = Self::round_floor(round_start, Some(f));
                        self.mark_payees(wallet, &paid[before..], floor)?;
                        // P6-X98 (X69f review C5): and for a coin it books, as
                        // step 2 does: the round's end is the first to see it.
                        if let Some(floor) = floor {
                            self.note_new_coin(&ph.events, floor)?;
                        }
                        for ev in ph.events {
                            self.on_event(ev)?;
                        }
                        // P6-G02 (finding 056): the marker moves only AFTER
                        // every rescan delivery is stored — the `mark_paid`
                        // above and the `on_event` booking. An error (or a
                        // process death) between the store and the persist
                        // then leaves the capped value `cap_scanned_height(f)`
                        // wrote earlier in this block (the fork point), so the
                        // next round re-asks from the fork point and re-covers
                        // these blocks instead of marking them scanned with
                        // their payments still missing (they would go missing
                        // until a restore). The batch loops do exactly this:
                        // `apply_scan_batch` then `persist_scanned_height`.
                        self.persist_scanned_height(resume);
                        // P6-X45b (X52a review C3): a hold that cleared in
                        // this round said `Scanning` (the side's scan step
                        // had not reached the tip), and this rescan has now
                        // moved the marker there. Say so here: no batch of
                        // a later round moves the marker again before the
                        // next block.
                        let tip = self.tip.height;
                        if self.scan_sync_owed && resume >= tip {
                            self.emit_steady(tip);
                        }
                    }
                    Err(e) => eprintln!(
                        "spv: mid-round fork rescan from {from} failed: {e} (the capped resume point stays — the next round re-asks)"
                    ),
                }
            }
        }
        // P4F-13 (Fable F017): the round's payments mark the paid own
        // addresses used; while the gap window keeps growing, the grown
        // set goes to the side and the round's range is re-scanned with
        // it (the startup loop's pass shape, one-shot per pass). The
        // appear case (P5-A0-F2) re-enters the same block with an empty
        // `paid`: the appeared set is itself the growth (0 → N).
        // P6-X27 (a4F F4): behind the coverage gate. P6-X34: the round's
        // one gate, `hold_uncovered` (X27's own `rescan_covered` did the
        // same job and is gone: two gates fought over `uncovered_below`).
        // An appeared wallet is found again next round; a growth keeps its
        // stored floor (P6-X19), whose re-check is gated at the round's top.
        let rescan_start = rescan_start.filter(|_| !paid.is_empty() || appear_start.is_some());
        if let Some(start) = rescan_start.filter(|&s| !self.hold_uncovered(s)) {
            self.mark_payees(wallet, &paid, Some(start.saturating_sub(1)))?;
            let grown = wallet.watch().map_err(Self::map_side)?;
            if watch_gained(self.watch(), &grown) {
                let floor = self.gain_floor(&self.watch, &grown, start.saturating_sub(1))?;
                // Hand the grown set to the scan side: its next session
                // detects the watch mismatch, tears down and rebuilds
                // the bloom from the wallet's stable partition key —
                // that rebuild IS the bloom reload (extend_watch).
                self.side.extend_watch(&grown).map_err(Self::map_side)?;
                self.set_watch(grown.clone());
                if appear_start.is_some() {
                    // X15-R finding 1: a wallet that appeared mid-run has
                    // NO marker yet. The rollback writes the range's floor
                    // then (it never lowers a stored marker here: `start`
                    // is the marker + 1), so a first batch that fails or
                    // is paused leaves a marker for the side's scan step
                    // to resume from. P6-X15 (X03-R): NOT best-effort; a
                    // failed write is held in `pending_rewind`.
                    if self.hidden_list.is_some() {
                        // P6-X123: an import into the running app scans HERE,
                        // not in the startup phase: its range is frozen as
                        // there, or nothing of it is read in full. The blocks
                        // read before were matched against no wallet.
                        self.hidden_fetched.clear();
                        self.freeze_catchup(start);
                    }
                    self.rollback_scanned_height(start.saturating_sub(1))?;
                    self.appear_scan(wallet, start, grown)?;
                } else {
                    // P6-X69 (the owner, 11-27: "the balance should never go
                    // down unless a rescan produces less coins"; "only
                    // adding new block data after that"): a steady round
                    // whose payments grew the watch does NOT roll the
                    // marker back and scan its range again as a first
                    // scan. The side's step-2 batches ran with the
                    // narrower watch, so the round's floor is stored (not
                    // best-effort: `pending_growth_floor` holds a failed
                    // write) and the re-check below covers the range once.
                    self.note_growth_floor(floor)?;
                }
            }
        }
        // P6-X69: the ONE growth mechanism. A floor this round stored (a
        // steady round's payment, an appeared wallet's first scan, a
        // withheld payment booked from its block) is checked now, in the
        // same round, by the re-check with its cursor. A round whose top
        // re-check was held, paused or failed leaves it to the next round.
        let recheck_failed = match recheck_failed {
            None if recheck_done && !rl_spv::scan::scanner::scan_paused() => {
                match self.recheck_grown_range(wallet)? {
                    Recheck::ScanFailed(e) => Some(e),
                    _ => None,
                }
            }
            other => other,
        };
        // A re-check ran in this round (at its top or just now): say where
        // the scan stands. Only a settled scan reads steady.
        // Review r1 C6: or step 2 moved the marker (see
        // `steady_owed_at_round_end`). One line for both.
        let recheck_ran = std::mem::take(&mut self.recheck_ran);
        let step_moved = std::mem::take(&mut self.steady_owed_at_round_end);
        // P6-X123: or an appeared wallet's scan ended and its blocks are still
        // to be read in full: the pass that reads them owes the report.
        if recheck_ran || step_moved || (appear_start.is_some() && self.tail_owed()) {
            self.emit_steady(self.tip.height);
        }
        // P6-X77-f1: a round that owes no report can still be the one that
        // settles the scan.
        self.note_settled();
        self.round_prev_tip = None;
        self.appear_round = false;
        // P4F-5 decision 1: each steady round re-runs the asset-metadata
        // resolution step (throttled per asset inside).
        self.resolve_held_assets();
        self.note_scan_covered();
        // P6-X52b (X34 review C6): the scan a pump-path header extension
        // was fetched for is done — hand the header space back.
        self.prune_after_pump_scan(wallet);
        // P7-S8-7 (item 4): a round ends — settle an owed
        // `BalanceChanged` before the round's result (a throttled batch
        // of a cut re-check or appear scan left one; otherwise a no-op).
        self.settle_owed_balances()?;
        match recheck_failed {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// P5-A0-F2 / P5-FX-004a: the first scan of a wallet that APPEARED
    /// while the app runs (a restore, an import), from `start` to the tip
    /// in height batches like the startup scan: each batch's payees are
    /// marked (P5-A0-F3: before its events are booked), its events and its
    /// resume point commit together, and a pause or a stop ends the scan
    /// at the last finished batch.
    ///
    /// P6-X69: ONE pass. Growth (P6-F011's mid-pass hand-over included) no
    /// longer starts the range again: the pass leaves its floor and
    /// [`Self::pump`] runs the re-check right after. And the withheld
    /// entries are settled from their full blocks here too (mid-pass once
    /// the frontier has outrun them, and at the pass end), as in the
    /// startup scan: before, this path never resolved one, and a single
    /// bloom false positive pinned the marker for good.
    fn appear_scan(
        &mut self,
        wallet: &impl WalletWatch,
        start: u64,
        mut grown: WatchSet,
    ) -> Result<(), CoreError> {
        let stopping =
            || rl_spv::scan::scanner::scan_paused() || rl_spv::scan::scanner::stop_requested();
        set_scan_state(ScanState::Initial);
        // P6-X60: the pass slot clears however the scan ends.
        let _pass_clear = ScanPassClear;
        bump(|c| c.passes += 1);
        let floor = start.saturating_sub(1);
        let mut cursor = start;
        let mut batch: Vec<(Hash256, u64)> = Vec::new();
        let mut more: Vec<Hash160> = Vec::new();
        let mut grew_between_batches = false;
        // P6-F015: the lowest withheld height last resolved mid-pass.
        let mut last_resolved_min: Option<u64> = None;
        // P5-FX-020c (Fable 020 item 5): per-batch sync progress.
        let sync_started = Instant::now();
        let mut sync_batches = 0u32;
        // The last batch: its frontier, its stored resume point, and its
        // progress line (P6-X60: said after the pass decision).
        let (top, stored, last_batch) = loop {
            if stopping() {
                // P7-S8-7 (item 4): a stop sends the owed
                // `BalanceChanged` first.
                let _ = self.settle_owed_balances();
                return Ok(());
            }
            let sc = match self.side.scan_batch(&grown, cursor) {
                Ok(sc) => sc,
                // The side's scanner saw the pause (or the stop) at its
                // own batch boundary — the same end, from the side's seat.
                Err(_e) if stopping() => {
                    let _ = self.settle_owed_balances();
                    return Ok(());
                }
                Err(e) => {
                    let _ = self.settle_owed_balances();
                    return Err(Self::map_side(e));
                }
            };
            bump(|c| c.batches += 1);
            let before = more.len();
            for ev in &sc.events {
                self.collect_paid(ev, &mut more);
            }
            if let Err(e) = self.mark_payees(wallet, &more[before..], Some(floor)) {
                // P7-S8-7 (item 4): an error exit sends the owed one first.
                let _ = self.settle_owed_balances();
                return Err(e);
            }
            // P6-F011 (step 1): the batch's `mark_paid` may have grown the
            // window mid-pass. Hand the new elements to the running
            // session so THIS pass's later batches already cover them.
            let grown_batch = match wallet.watch() {
                Ok(w) => w,
                Err(e) => {
                    let _ = self.settle_owed_balances();
                    return Err(Self::map_side(e));
                }
            };
            if watch_gained(&grown, &grown_batch) {
                // P6-X19: the floor goes to disk before this batch moves
                // the marker.
                let floor = match self.gain_floor(&grown, &grown_batch, floor) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = self.settle_owed_balances();
                        return Err(e);
                    }
                };
                if let Err(e) = self.note_growth_floor(floor) {
                    let _ = self.settle_owed_balances();
                    return Err(e);
                }
                if let Err(e) = self.side.extend_watch(&grown_batch) {
                    eprintln!(
                        "spv: extend_watch rejected the grown watch mid-pass ({e}); \
                         the re-check covers it"
                    );
                }
                self.set_watch(grown_batch);
                grown = self.watch.clone();
                grew_between_batches = true;
            }
            // The batch's highest fully-scanned height, capped below the
            // lowest unsettled withheld height seen so far this pass.
            batch.extend(sc.withheld.iter().cloned());
            let resume_of = |list: &[(Hash256, u64)]| match lowest_withheld(list) {
                Some(h) => sc.scanned.min(h.saturating_sub(1)),
                None => sc.scanned,
            };
            let mut resume = resume_of(&batch);
            // P6-X69e (X69 review C3): as in the startup scan.
            if let Err(e) = self.note_new_coin(&sc.events, floor) {
                // P7-S8-7 (item 4): an error exit sends the owed one first.
                let _ = self.settle_owed_balances();
                return Err(e);
            }
            // P6-V41a: the events and the resume point in ONE transaction.
            if let Err(e) = self.apply_scan_batch_with_marker(&sc.events, Some(resume)) {
                // P7-S8-7 (item 4): a failed batch sends the owed
                // `BalanceChanged` first.
                let _ = self.settle_owed_balances();
                return Err(e);
            }
            if let Some(low) = lowest_withheld(&batch)
                && sc.scanned.saturating_sub(low) >= RESOLVE_GAP_BLOCKS
                && last_resolved_min != Some(low)
            {
                last_resolved_min = Some(low);
                if let Err(e) = self.resolve_withheld(wallet, &mut batch, Some(floor)) {
                    // P7-S8-7 (item 4): an error exit sends the owed one
                    // first.
                    let _ = self.settle_owed_balances();
                    return Err(e);
                }
                let raised = resume_of(&batch);
                if raised != resume {
                    self.persist_scanned_height(raised);
                    resume = raised;
                }
            }
            sync_batches += 1;
            let eta = (sync_batches >= 2)
                .then(|| Self::scan_eta(start, sc.scanned, self.tip.height, sync_started));
            if sc.done {
                // P6-X45b: the appear scan reached its end and reports it
                // itself; the Sync its `Tip` put on the tab is not owed.
                self.scan_sync_owed = false;
                break (sc.scanned, resume, (sc.scanned, eta));
            }
            // P6-X69f: as in the startup scan, never "Scanning tip of tip".
            if sc.scanned < self.tip.height {
                self.emit_sync(SyncPhase::Scanning, sc.scanned, self.tip.height, eta);
            }
            cursor = sc.scanned + 1;
        };
        // The pass-end resolve, BEFORE the growth decision: a payment it
        // books is growth too.
        if !batch.is_empty() {
            self.resolve_withheld(wallet, &mut batch, Some(floor))?;
            let raised = match lowest_withheld(&batch) {
                Some(h) => top.min(h.saturating_sub(1)),
                None => top,
            };
            if raised != stored {
                self.persist_scanned_height(raised);
            }
        }
        eprintln!("scan: main pass done at {top}");
        let wider = wallet.watch().map_err(Self::map_side)?;
        let grows = grew_between_batches || watch_gained(&grown, &wider);
        self.emit_pass_end(Some(last_batch), grows, 0, start);
        if grows {
            let floor = self.gain_floor(&grown, &wider, floor)?;
            self.note_growth_floor(floor)?;
            if watch_gained(&grown, &wider) {
                self.side.extend_watch(&wider).map_err(Self::map_side)?;
            }
        } else {
            // P6-X19: the whole range is stored with the final window —
            // the floor is settled.
            self.settle_growth_floor(start)?;
        }
        self.set_watch(wider);
        // P7-S8-7 (item 4): the appear scan ends with its round — settle
        // any owed `BalanceChanged` first (a `ScanDone` last batch
        // computed in its own flush, so this is a no-op there).
        self.settle_owed_balances()?;
        Ok(())
    }

    /// P6-X52b (X34 review C6): the startup scan's header prune (P6-A2k,
    /// PLAN §4.6) for a store the PUMP extended down. A wallet restored or
    /// imported while the app runs, or a resume point below the store's
    /// base, makes the side fetch headers down to the wallet's cover (down
    /// to genesis: about 117 MB). The prune ran only after a startup scan,
    /// so the store kept that size until the next app start. Now the side
    /// gets the same call at the end of the round in which the scan those
    /// headers were fetched for has reached the tip.
    ///
    /// The prune waits (it stays owed) while a scan may still read the
    /// older headers:
    /// - a hold stands (the extension has not landed, or a fork rescan is
    ///   held below the base);
    /// - a marker rewind or a growth floor waits to be written;
    /// - the wallet is not adopted yet (an empty watch), or the scan is
    ///   paused;
    /// - a growth floor is set or cannot be read (its re-check reads the
    ///   blocks from the floor up);
    /// - blocks of the full-block tail are unread ([`Self::tail_owed`], P6-X123:
    ///   each is proved against its stored header);
    /// - the stored marker is unset, unreadable or below the tip (a failed
    ///   or withheld batch, a rewind, an appeared wallet's unfinished
    ///   scan), or no tip is known.
    ///
    /// With all of that clear every block through the tip is scanned and
    /// booked with the final window, as after the startup scan; the side
    /// keeps what the ledger's rows need (`min_tx_height`) and its own
    /// verification floors. A prune that came too early would lose
    /// nothing either: the coverage gate holds a scan below the new base
    /// and the store is extended again.
    ///
    /// Best-effort, as at startup, and asked once: `prune_owed` is cleared
    /// before the side's call, and the side reports no result. A prune
    /// that fails there is logged and NOT tried again in this run (no
    /// later round owes one, unless a new hold comes); the store keeps
    /// the extended headers until the next app start, whose startup scan
    /// prunes (P6-X45b, X52b review C1).
    fn prune_after_pump_scan(&mut self, wallet: &impl WalletWatch) {
        if !self.prune_owed
            || self.tail_owed()
            || self.pump_uncovered
            || self.pending_rewind.is_some()
            || self.pending_growth_floor.is_some()
            || self.watch.is_empty()
            || rl_spv::scan::scanner::scan_paused()
            || !matches!(self.growth_floor(), Ok(None))
        {
            return;
        }
        let tip = self.tip.height;
        let marker = self
            .wallet_db
            .as_deref()
            .and_then(|path| {
                self.with_settings(path, |c| settings_get_on(c, "scanned_height"))
                    .ok()
                    .flatten()
            })
            .and_then(|s| s.parse::<u64>().ok());
        if tip == 0 || marker.is_none_or(|m| m < tip) {
            return;
        }
        self.prune_owed = false;
        self.side.prune_after_scan(wallet.min_tx_height());
    }

    /// P6-X123 (mainnet): [`Self::scan_covered`] for a scan that ended in a
    /// round (an import into the running app), as the startup phase sets it.
    /// The first-scan flag now stands until the tail is read too, and a find
    /// there would otherwise widen its floor to the wallet's start.
    fn note_scan_covered(&mut self) {
        if self.hidden_list.is_some()
            && !self.scan_covered
            && !self.pump_uncovered
            && self.pending_rewind.is_none()
            && self.pending_growth_floor.is_none()
            && !self.watch.is_empty()
            && !rl_spv::scan::scanner::scan_paused()
            && self.tip.height > 0
            && self.stored_marker().is_some_and(|m| m >= self.tip.height)
            && matches!(self.growth_floor(), Ok(None))
        {
            self.scan_covered = true;
        }
    }

    /// P4F-13 (Fable F017): the own addresses a delivered tx pays — its
    /// outputs ([`Self::payout_hash160`]: plain P2PKH and, P6-AS7, asset
    /// scripts) whose hash160 is in the current watch set, deduped within
    /// `paid`. Marking them used is what grows the gap window;
    /// the rescan that follows covers the round's range with the wider
    /// set.
    fn collect_paid(&self, ev: &SpvEvent, paid: &mut Vec<Hash160>) {
        let tx = match ev {
            SpvEvent::ScanTx { tx, .. } | SpvEvent::Seen { tx, .. } => tx,
            _ => return,
        };
        // P6-V41a (finding 057 item 2): the set beside `self.watch`.
        for out in &tx.outputs {
            if let Some(h) = Self::payout_hash160(&out.script)
                && self.watch_members.contains(&h)
                && !paid.contains(&h)
            {
                paid.push(h);
            }
        }
    }

    /// The runtime-observed connection count (feeds `SyncProgress.peers`;
    /// slots/subnets are side-owned state and stay 0 = untracked).
    fn peer_count(&self) -> u32 {
        self.peers.load(Ordering::Relaxed)
    }

    /// The 48 h drop sweep (PLAN §5.9): own txs unseen for ≥
    /// [`OWN_DROP_SECS`] move to `Dropped` (terminal) and leave the
    /// registry. Returns their txids.
    ///
    /// P4-B1-F5 decision 4: an own HIDDEN tx with unfetched heights is
    /// never dropped — a missed full-block confirm would free inputs that
    /// a mined version still spends (the balance goes too high, the next
    /// send picks spent coins). Once its heights are all fetched (or it is
    /// confirmed), the normal drop applies.
    ///
    /// P6-X26: an entry whose ledger row is gone (an undone send) has
    /// nothing to drop and just leaves the registry; `on_drop` answered
    /// `UnknownTx` for it, and the sweep stopped there on every tick. An id
    /// the ledger refuses no longer stops the rest of the due list either:
    /// the first error is returned after the whole list ran.
    ///
    /// P6-X45b (review C4): nothing is dropped while the wallet's scan is
    /// behind the tip (`scan_behind_tip`). "Unseen for 48 h" only
    /// means "not mined" for the blocks the scan has read. A backup
    /// restored while the app runs brings its unmined own sends with their
    /// old times (the attach reloads them), and when that round's scan was
    /// held, paused or failed, this sweep ran before the scan could find
    /// such a send mined: its inputs were freed and offered to the next
    /// send, though a block may already spend them. The sweep waits; the
    /// first tick after the scan reaches the tip applies the rule again.
    ///
    /// P6-X80 (X45b-d1 review C2): nor while the sends an attach reloaded
    /// have had no mempool look with the wallet's watch
    /// (`mempool_look_owed`). The attach round's mempool step ran with the
    /// old, empty watch; when its appear scan reached the tip, this sweep
    /// dropped a reloaded send older than 48 h that peers still relay, and
    /// its coins were offered to a second payment. A startup looks
    /// (Scan, then Mempool) before its first tick.
    ///
    /// P6-X80 (X80 review C1): nor a send an old backup's hold still asks
    /// about (`unanswered_hold`). Such a send is unseen for 48 h by
    /// definition and nothing re-sends it while the question waits, so the
    /// first tick after the attach dropped it, seconds after the restore:
    /// the question was gone before the user could unlock, and an open
    /// card's "Send again" sent nothing. It stays pending, its coins
    /// reserved, until the answer: "Don't send" lets the next tick drop it,
    /// "Send again" gives it a fresh 48 h clock.
    pub fn tick(&mut self) -> Result<Vec<Txid>, CoreError> {
        let now = (self.clock)();
        let due = self.own.due_for_drop(now);
        if !due.is_empty() && (self.mempool_look_owed || self.scan_behind_tip()) {
            return Ok(Vec::new());
        }
        let held_at = if due.is_empty() {
            None
        } else {
            self.unanswered_hold()
        };
        let mut dropped = Vec::new();
        let mut first_err = None;
        for id in &due {
            // P6-X79: a Conflicted row (a send that lost a double spend)
            // has nothing to drop either; it just leaves the registry.
            if self.own_row_settled(id) {
                self.own.drop(*id);
                self.hidden_start.remove(id);
                continue;
            }
            if self.hidden_protected(id) {
                continue;
            }
            if held_at.is_some_and(|at| self.own.first_seen(*id).is_none_or(|t| t <= at)) {
                continue;
            }
            if let Err(e) = self.apply_ledger(&LedgerEvent::Dropped { txid: *id }) {
                first_err.get_or_insert(e);
                continue;
            }
            self.own.drop(*id);
            dropped.push(*id);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(dropped),
        }
    }

    /// P6-X80 (X80 review C1): `Some(T)` while the wallet file carries an
    /// old backup's hold the user has not answered (`ask T`): [`Self::tick`]
    /// keeps the sends recorded at or before `T`. A failed read is
    /// `Some(u64::MAX)`, which keeps every due send this tick (the drop
    /// frees coins, so it fails closed; the next tick reads again). No
    /// wallet file, no hold, an answered one (`keep T`) or an unparseable
    /// value (no question can be asked about it; the rebroadcast still
    /// holds everything) is `None`. Read only when a drop is due.
    fn unanswered_hold(&self) -> Option<u64> {
        let path = self.wallet_db.as_deref()?;
        match self.with_settings(path, |c| settings_get_on(c, OLD_SENDS_HOLD_KEY)) {
            Ok(v) => match parse_sends_hold(v.as_deref()) {
                SendsHold::Before { at, asking: true } => Some(at),
                SendsHold::None | SendsHold::Before { .. } | SendsHold::All => None,
            },
            Err(_) => Some(u64::MAX),
        }
    }

    /// P6-X45b (review C4): whether the attached wallet's scan resume point
    /// (`scanned_height`) is below the header tip, so blocks that may hold
    /// an own send are still unread. No marker at all (a wallet never
    /// scanned to the end) or an unreadable one counts as behind: the drop
    /// frees coins, so it fails closed. A runtime without a wallet db (no
    /// wallet, or a standalone test runtime) has no scan marker and is
    /// never behind. Read only when a drop is due (one settings read).
    fn scan_behind_tip(&self) -> bool {
        if self.ledger.is_none() {
            return false;
        }
        let Some(path) = self.wallet_db.as_deref() else {
            return false;
        };
        self.read_setting(path, "scanned_height")
            .and_then(|s| s.parse::<u64>().ok())
            .is_none_or(|h| h < self.tip.height)
    }

    /// P5-FX-011 (Fable 011): publish the live side's peer facts — the
    /// handshaken count and distinct /16 subnets of this round, composed
    /// with the configured limit — as `PeersChanged`, but ONLY when the
    /// summary changes (a steady mesh re-handshakes to the same peers
    /// every round; the UI would otherwise be told "peers changed" for
    /// no change). The count also feeds `SyncProgress.peers`.
    ///
    /// Below the limit the wallet is starved (fewer relays than
    /// configured slots): `CoreWarning::LowPeers` fires once per dip,
    /// not every round — the `low_peers_dip` latch holds until the
    /// count recovers to the limit, so a 3/8 session warns once, and a
    /// later 3→9→3 drop warns again on the second dip.
    pub fn publish_peers(&mut self) {
        let (connected, distinct_subnets) = self.side.peer_facts();
        let summary = PeerSummary {
            connected,
            limit: self.peer_limit,
            distinct_subnets,
        };
        if summary != self.peer_summary {
            self.peer_summary = summary;
            self.peers.store(connected, Ordering::SeqCst);
            self.emit(Event::PeersChanged(summary));
        }
        if summary.connected < summary.limit {
            if !self.low_peers_dip {
                self.low_peers_dip = true;
                self.emit(Event::Warning(CoreWarning::LowPeers(summary.connected)));
            }
        } else {
            self.low_peers_dip = false;
        }
    }

    /// P6-W13: the startup phases' peer-facts publication (headers,
    /// finality, scan). The side's handshaken peers ARE the phase's
    /// working peers — the header pass, SML/sporks/ChainLock and the
    /// scan all fetch through them — so this publishes the same
    /// [`PeerSummary`] facts as [`Self::publish_peers`], with two
    /// startup-only rules:
    ///
    /// 1. The counter refreshes on EVERY call — even an unchanged
    ///    summary — so the `SyncProgress.peers` that the next
    ///    `emit_sync` carries is the phase's live count, not a
    ///    value frozen at the last change (before P6-W13 it stayed 0
    ///    for the whole startup: the only feeders were the never-run
    ///    `on_new_peer` seam, removed by this card, and the steady
    ///    round's `publish_peers`, which runs only after).
    /// 2. The `PeersChanged` emission is throttled to at most one per
    ///    [`PEERS_CHANGED_THROTTLE`] (1 s): the scan's per-batch calls
    ///    can outpace a real peer change, while the steady round
    ///    (~1 s apart) keeps its change-only rule.
    ///
    /// The `LowPeers` dip latch stays steady-round-only: a fresh
    /// process starts at 0/limit by construction, so a startup dip
    /// warning would fire on the way to the first handshake.
    pub fn publish_peers_startup(&mut self) {
        let (connected, distinct_subnets) = self.side.peer_facts();
        let summary = PeerSummary {
            connected,
            limit: self.peer_limit,
            distinct_subnets,
        };
        self.peers.store(connected, Ordering::SeqCst);
        if summary != self.peer_summary {
            let now = Instant::now();
            if self
                .last_startup_peer_publish
                .is_none_or(|last| now.duration_since(last) >= PEERS_CHANGED_THROTTLE)
            {
                self.peer_summary = summary;
                self.last_startup_peer_publish = Some(now);
                self.emit(Event::PeersChanged(summary));
            }
        }
    }

    /// P5-FX-011 (the owner's D8) + P6-W7: reload the unmined own-tx set
    /// from the ledger at startup — a new process starts with an empty
    /// registry, and the ledger's `OwnBroadcast` rows are the persistent
    /// record. `on_own_broadcast` marks those rows
    /// (`transactions.is_own`, schema v7), so the filter reads EXACTLY
    /// the own-unmined set, whatever the relay count has grown to: a row
    /// our own broadcast created that peers later re-relayed back (≥ 2
    /// relayers while still Pending — P5-FX-RB-R N1) is included too,
    /// while foreign rows (never marked) stay out; the legacy
    /// `relay_peer_count < 2` heuristic it replaced could not tell those
    /// two apart once the count grew. Mined or 48 h-dropped rows are not
    /// `Pending` and stay out. Idempotent: `register` ignores txids
    /// already tracked (a retry of a failed startup re-reads the same
    /// rows). Returns the number of txs newly registered.
    pub fn reload_own_unmined(&mut self) -> Result<usize, CoreError> {
        let Some(ledger) = self.ledger.as_ref() else {
            return Ok(0);
        };
        let conn = ledger.db().conn();
        let mut stmt = conn
            .prepare(
                "SELECT txid, raw, time FROM transactions \
                 WHERE status NOT IN ('Confirmed', 'Final') \
                 AND status = 'Pending' AND is_own = 1 AND raw NOT NULL",
            )
            .map_err(|e| CoreError::Io(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| CoreError::Io(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CoreError::Io(e.to_string()))?;
        let mut loaded = 0;
        for (id, raw, time) in rows {
            let arr: Result<&[u8; 32], _> = id.as_slice().try_into();
            let Ok(id) = arr else {
                continue;
            };
            let Ok(tx) = RawTx::decode(&mut Decoder::new(&raw)) else {
                // corrupt raw bytes: the row stays as-is (a later
                // Seen/Mined transition or the 48 h drop resolves it)
                continue;
            };
            let id = Txid::from_stored(*id);
            if !self.own.is_tracked(id) {
                self.own.register(&tx, time.max(0) as u64);
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    /// P6-X80: the user chose "Send again" for the old sends a restored
    /// backup brought back (those recorded at or before `before`). Each
    /// starts a fresh 48 h clock, as a send made now does (the drop would
    /// otherwise take it before its first re-send), and the next steady
    /// round re-sends at once. Returns how many sends that touched.
    pub(crate) fn release_held_sends(&mut self, before: u64) -> usize {
        let now = (self.clock)();
        let ids: Vec<Txid> = self
            .own
            .entries
            .iter()
            .filter(|(_, e)| e.first_seen <= before)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.own.mark_seen(*id, now);
        }
        if !ids.is_empty() {
            self.last_rebroadcast = None;
        }
        ids.len()
    }

    /// We broadcast `tx` (B3-2's `confirm` hands the signed tx over):
    /// record the `OwnBroadcast` ledger fact and join the rebroadcast
    /// registry. Re-registering an already-tracked txid is a no-op.
    pub fn register_own(&mut self, tx: &RawTx) -> Result<(), CoreError> {
        let now = (self.clock)();
        let is_new = self.own.register(tx, now);
        if is_new {
            self.apply_ledger(&LedgerEvent::OwnBroadcast { tx: tx.clone() })?;
            // P4-B1-F5 decision 2: a hidden tx records its first-sight
            // tip — its confirmation range starts there (a normal tx
            // never causes a fetch).
            if tx.hidden_from_filtered_blocks() {
                self.hidden_start.insert(tx.txid(), self.tip.height);
            }
        }
        Ok(())
    }

    /// P6-X01 (finding 103): record an own send BEFORE it goes to the
    /// network — the durable `OwnBroadcast` ledger fact (the row, its
    /// change coin, the hold on its inputs) and the rebroadcast registry.
    /// No event is emitted: the send is announced by [`Self::announce_own`]
    /// once the broadcast returned, or removed again by [`Self::undo_own`]
    /// when the network provably did not take it. Returns `true` when this
    /// call created the record (`false`: the wallet already knew the tx).
    ///
    /// P6-X26: the ledger ROW decides whether the wallet knew the tx, not
    /// the registry. A retry of an undone send builds the same txid
    /// (nlocktime 0, the reused change address); a registry entry left
    /// behind by the undo made it "known", so the retry went out with no
    /// row and no hold on its inputs. A missing row is written now and the
    /// call returns `true` (a failed broadcast undoes it). A read error
    /// fails closed: nothing recorded, nothing sent. No ledger (no wallet):
    /// the registry decides, as before.
    pub fn record_own(&mut self, tx: &RawTx) -> Result<bool, CoreError> {
        let id = tx.txid();
        let tracked = self.own.is_tracked(id);
        let has_row = match &self.ledger {
            Some(l) => l.status_of(&id).map_err(map_ledger)?.is_some(),
            None => tracked,
        };
        let known = has_row;
        if !tracked || !has_row {
            // The ledger first: a failed write leaves no registry entry.
            if let Some(l) = &mut self.ledger {
                l.apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
                    .map_err(map_ledger)?;
                if !self.batch_tx_open {
                    bump(|c| c.txs_committed += 1);
                }
            }
            // A leftover entry of an undone attempt restarts with this
            // record (a fresh 48 h clock).
            self.own.drop(id);
            let now = (self.clock)();
            self.own.register(tx, now);
            if tx.hidden_from_filtered_blocks() {
                self.hidden_start.insert(id, self.tip.height);
            }
        }
        Ok(!known)
    }

    /// P6-X01: the broadcast of a recorded own send returned (accepted or
    /// unconfirmed). Join the registry if the record was written while the
    /// runtime was checked out, and emit the `BalanceChanged` + `TxChanged`
    /// the record held back. Writes nothing to the ledger: a row that is
    /// gone (undone meanwhile) is not brought back. A runtime without a
    /// ledger (no wallet) only keeps the registry, as before.
    pub fn announce_own(&mut self, tx: &RawTx) -> Result<(), CoreError> {
        let id = tx.txid();
        if self.ledger.is_some() && !self.has_tx_row(&id) {
            return Ok(());
        }
        if !self.own.is_tracked(id) {
            let now = (self.clock)();
            self.own.register(tx, now);
            if tx.hidden_from_filtered_blocks() {
                self.hidden_start.insert(id, self.tip.height);
            }
        }
        if let Some(batch) = &mut self.scan_batch {
            batch.push(id);
            return Ok(());
        }
        let Some(l) = &self.ledger else {
            return Ok(());
        };
        let b = l.balances().map_err(map_ledger)?;
        send_ev(
            self.bus.as_ref(),
            &self.events,
            Event::BalanceChanged(map_balances(b)),
        );
        match crate::queries::summary_for(l, &id) {
            Ok(s) => send_ev(self.bus.as_ref(), &self.events, Event::TxChanged(s)),
            Err(e) => send_ev(
                self.bus.as_ref(),
                &self.events,
                Event::Warning(CoreWarning::Message(format!("event summary read: {e}"))),
            ),
        }
        Ok(())
    }

    /// P6-X01: the network provably did not take a send this wallet had
    /// just recorded ([`Self::record_own`]): undo the provisional ledger
    /// record (`OwnBroadcastUndone` — a no-op for a row a peer relayed, a
    /// lock or a block reached) and, when the row is gone, leave the
    /// rebroadcast registry. The inputs are spendable again.
    pub fn undo_own(&mut self, id: Txid) -> Result<(), CoreError> {
        if let Some(l) = &mut self.ledger {
            l.apply(&LedgerEvent::OwnBroadcastUndone { txid: id })
                .map_err(map_ledger)?;
            if !self.batch_tx_open {
                bump(|c| c.txs_committed += 1);
            }
        }
        if self.has_tx_row(&id) {
            // The network knows it: it stays an own tx. P6-X26-R: a send
            // recorded db-only (the runtime was checked out) is in no
            // registry yet; the kept row joins it now, as a restart's reload
            // would do, so the rebroadcast and the 48 h rule cover it.
            if !self.own.is_tracked(id) {
                self.reload_own_unmined()?;
            }
            return Ok(());
        }
        self.own.drop(id);
        self.hidden_start.remove(&id);
        if self.scan_batch.is_none()
            && let Some(l) = &self.ledger
        {
            // P6-X83 (X56 review C1, the twin of `undo_own_on_db`): the row
            // is gone and the registry dropped it whatever this read says. A
            // failed read only costs the `BalanceChanged` (the next ledger
            // apply or attach emits a fresh one); it must not turn "undone"
            // into "may still go through" and queue a settled undo.
            match l.balances() {
                Ok(b) => send_ev(
                    self.bus.as_ref(),
                    &self.events,
                    Event::BalanceChanged(map_balances(b)),
                ),
                Err(e) => eprintln!("spv: balance read after an undone send failed: {e}"),
            }
        }
        Ok(())
    }

    /// P6-X26: the ledger provably holds no row for `id` (an undone send).
    /// A read error is not "gone"; no ledger (no wallet) never is.
    fn own_row_gone(&self, id: &Txid) -> bool {
        self.ledger
            .as_ref()
            .is_some_and(|l| matches!(l.status_of(id), Ok(None)))
    }

    /// P6-X79: the ledger holds `id` as `Conflicted` (it lost a double
    /// spend). Such a send is never re-sent and never dropped (the ledger
    /// refuses to drop it). A read error is not "conflicted".
    fn own_row_conflicted(&self, id: &Txid) -> bool {
        self.ledger
            .as_ref()
            .is_some_and(|l| matches!(l.status_of(id), Ok(Some(TxStatus::Conflicted))))
    }

    /// P6-X79: a registry entry with nothing left to send or drop: its row
    /// is gone (an undone send, P6-X26) or `Conflicted`.
    fn own_row_settled(&self, id: &Txid) -> bool {
        self.own_row_gone(id) || self.own_row_conflicted(id)
    }

    /// P6-X79 item 3: a peer reported the own send `id` as a double spend
    /// (0x12 `txn-mempool-conflict`). Its ledger row is marked so its own
    /// change is not offered to new sends while it stays unconfirmed (see
    /// [`Ledger::note_conflict_reported`]); the send itself, its holds and
    /// the balances do not change, so nothing is emitted. No ledger: no-op.
    pub fn note_conflict_reported(&mut self, id: Txid) -> Result<(), CoreError> {
        if let Some(l) = &mut self.ledger {
            l.note_conflict_reported(&id).map_err(map_ledger)?;
        }
        Ok(())
    }

    /// P6-X26: settle an undo that was queued while this runtime was checked
    /// out ([`spv_undo_own`]). The row is gone: the send leaves the registry
    /// (the db-only undo emitted `BalanceChanged` when its balance read
    /// worked; best effort since P6-X56). The row is still
    /// there (the checked-out write failed, a4G F4): undo it again, which
    /// keeps a row the network has relayed meanwhile.
    fn settle_undone(&mut self, id: Txid) -> Result<(), CoreError> {
        if self.own_row_gone(&id) {
            self.own.drop(id);
            self.hidden_start.remove(&id);
            return Ok(());
        }
        self.undo_own(id)
    }

    /// P4-B1-F5 decision 1: the ledger rows that a full block can confirm
    /// — unmined (`Unverified`/`Pending`/`Instant`) rows whose raw tx is
    /// hidden from filtered blocks (v3, type > 5). Other normal rows never
    /// cause a fetch, with one exception (P6-M5): an own send that created
    /// no coin of ours (no change). Before P6-M5 its spent outpoint left the
    /// watch set at broadcast, so a block the scan had already passed never
    /// delivered it (the owner's 11-21 send stayed "Unconfirmed 0/6"); the
    /// full-block pass finds such a send from its first sight. New sends
    /// keep that outpoint watched (`watch_set`), so this mainly catches the
    /// sends an older build left stuck.
    pub fn waiting_hidden(&self) -> Result<Vec<(Txid, RawTx)>, CoreError> {
        let Some(ledger) = self.ledger.as_ref() else {
            return Ok(Vec::new());
        };
        let conn = ledger.db().conn();
        let mut stmt = conn
            .prepare(
                "SELECT t.txid, t.raw, \
                        (t.is_own = 1 AND NOT EXISTS \
                            (SELECT 1 FROM utxos u WHERE u.txid = t.txid)) \
                 FROM transactions t \
                 WHERE t.status NOT IN ('Confirmed', 'Final') \
                 AND t.status IN ('Unverified', 'Pending', 'Instant') AND t.raw NOT NULL",
            )
            .map_err(|e| CoreError::Io(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })
            .map_err(|e| CoreError::Io(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CoreError::Io(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, raw, no_change)| {
                let arr: Result<&[u8; 32], _> = id.as_slice().try_into();
                let Ok(id) = arr else {
                    return None;
                };
                let tx = RawTx::decode(&mut Decoder::new(&raw)).ok()?;
                if tx.hidden_from_filtered_blocks() || no_change {
                    Some((Txid::from_stored(*id), tx))
                } else {
                    None
                }
            })
            .collect())
    }

    /// P4-B1-F5 decision 2: the session-start lower bound for a tx whose
    /// first sight predates this session: `max(birthday_height, tip − 1440)`
    /// (the 48 h relay window — no peer relays older, so nothing can be
    /// confirmed older than the floor). The stored `birthday` is unix
    /// seconds and resolves exactly as [`Self::scan_start`]'s does (the
    /// newest stored header not newer than it).
    fn hidden_floor(&self, tip: u64) -> u64 {
        let win = tip.saturating_sub(OWN_HIDDEN_WINDOW_BLOCKS);
        let Some(db_path) = self.wallet_db.as_deref() else {
            return win;
        };
        let Some(birthday) = self
            .read_setting(db_path, "birthday")
            .and_then(|s| s.parse::<u64>().ok())
        else {
            return win;
        };
        match self.birthday_height(birthday) {
            Some(h) => win.max(h),
            // No stored header old enough to hold the birthday (or none
            // at all): the relay window alone bounds the range.
            None => win,
        }
    }

    /// P4-B1-F9 decision 2: the range start for a waiting hidden tx NOT
    /// seen this session (`hidden_start` has no entry for it): the wallet
    /// floor or the tx's first sight, whichever is higher. A tx cannot be
    /// mined before it was first seen, so the row's stored `first_seen`
    /// (unix seconds, resolved like [`Self::birthday_height`]: the newest
    /// stored header not newer than it) may start the range well past the
    /// 48 h window — otherwise every restart replans from `tip − 1440`
    /// and a short sync re-fetches the oldest ~20 blocks forever (P4-S2
    /// run 2: 90 min of 20 s syncs never reached the own future's block).
    /// The start sits [`FIRST_SIGHT_MARGIN_SECS`] before the first sight
    /// (P4-B1-R6). With no usable first sight — no row, `first_seen` 0 (the
    /// migration default), or no stored header old enough — the floor stands.
    fn first_sight_start(&self, tip: u64, id: &Txid) -> u64 {
        let floor = self.hidden_floor(tip);
        let Some(ledger) = self.ledger.as_ref() else {
            return floor;
        };
        let Ok(first_seen) = ledger
            .db()
            .conn()
            .query_row(
                "SELECT first_seen FROM transactions WHERE txid = ?1",
                params![id.as_bytes().to_vec()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
        else {
            // The row was just read by `waiting_hidden`, so a failure here
            // is a hard DB error, not a missing row: the floor stands.
            eprintln!("hidden-catchup: first-sight lookup failed; using the wallet floor");
            return floor;
        };
        let Some(first_seen) = first_seen.flatten().filter(|&f| f > 0) else {
            return floor; // no usable first sight stored
        };
        // The margin covers host-vs-miner clock skew and stale stamps
        // (see FIRST_SIGHT_MARGIN_SECS): never start past the tx's block.
        match self.birthday_height((first_seen as u64).saturating_sub(FIRST_SIGHT_MARGIN_SECS)) {
            Some(h) => floor.max(h),
            None => floor,
        }
    }

    /// P4-B1-F5 decision 4: an own tx is protected from the 48 h drop
    /// while it is hidden and some height between its start (or the
    /// session floor) and the tip is still unfetched.
    fn hidden_protected(&self, id: &Txid) -> bool {
        let start = match self.hidden_start.get(id) {
            Some(&s) => s,
            None => return false, // not a hidden tx tracked this session
        };
        (start..=self.tip.height).any(|h| !self.hidden_checked(h))
    }

    /// P6-X98: the full block at `height` was read, and is not owed a second
    /// read (`hidden_reread_from`).
    fn hidden_checked(&self, height: u64) -> bool {
        self.hidden_fetched.contains(&height)
            && self.hidden_reread_from.is_none_or(|from| height < from)
    }

    /// P6-X98: the full blocks from `height` up are owed a second read.
    fn owe_hidden_reread(&mut self, height: u64) {
        self.hidden_reread_from = min_height(self.hidden_reread_from, Some(height));
        self.uncheck_tail(height);
    }

    /// P6-X98: the growth floor that stands or waits to be written: the
    /// blocks above it are owed a re-check.
    fn owed_floor(&mut self) -> Result<Option<u64>, CoreError> {
        let stored = self.growth_floor()?;
        Ok(min_height(self.pending_growth_floor, stored))
    }

    /// P4-B1-F6 decision 3: the hash160 an output script pays, when it is
    /// a plain P2PKH or the 25-byte P2PKH prefix of an asset transfer
    /// script — the frame pays the address, the trailing `CAssetTransfer`
    /// carries the asset metadata (Core `BuildAssetTransaction`, spec 06).
    /// Malformed short scripts yield `None`, never a panic (rule 5).
    fn payout_hash160(script: &[u8]) -> Option<Hash160> {
        let rest = script.strip_prefix([0x76, 0xA9, 0x14].as_slice())?;
        if rest.len() < 22 {
            return None;
        }
        let (hash, trailer) = rest.split_at(20);
        if !trailer.starts_with([0x88, 0xAC].as_slice()) {
            return None;
        }
        // Exactly 25 bytes: a plain P2PKH. Longer: only an asset
        // transfer script may extend the frame (Core `IsAssetScript` —
        // byte 25 is OP_ASSET_ID, `rtm` marker at 27/28).
        if script.len() == 25 || Script::new(script.to_vec()).is_asset_script() {
            Some(Hash160::from_stored(hash.try_into().ok()?))
        } else {
            None
        }
    }

    /// P4-B1-F6 decision 3: true when `tx` pays a watched hash160 (plain
    /// P2PKH output or the P2PKH prefix of an asset script) or spends a
    /// watched outpoint — the same relevance the scan uses for filtered
    /// blocks.
    fn watches(&self, tx: &RawTx) -> bool {
        self.watches_with(tx, &self.watch_members)
    }

    /// [`Self::watches`] with the wallet's addresses given by `members` (a
    /// window that grew past this runtime's watch).
    fn watches_with(&self, tx: &RawTx, members: &HashSet<Hash160>) -> bool {
        for out in &tx.outputs {
            if let Some(h) = Self::payout_hash160(&out.script)
                && members.contains(&h)
            {
                return true;
            }
        }
        for inp in &tx.inputs {
            let op = OutPoint {
                txid: inp.prev_out.txid,
                vout: inp.prev_out.vout,
            };
            if self.watch.outpoints.contains(&op) {
                return true;
            }
        }
        false
    }

    /// P4-B1-F5 decision 2 + P4-B1-F6 decision 2: plan the heights to
    /// fetch this session — the union of the waiting hidden txs' ranges
    /// (`[start ..= tip]`, `start` the tip at first sight this session or
    /// the wallet floor) and the full-block catch-up tail of this session's
    /// scan range `(scanned_height, tip]` (decision 1,
    /// `tail_heights`). Each height is fetched at
    /// most once per session through the one shared cursor; a height
    /// without a stored header (never synced) is skipped — the pass must
    /// never abort sync (F5 decision 3). On a chain with a window, a gap
    /// longer than it warns once that the older remainder stays unchecked.
    ///
    /// P6-X123 (mainnet): the tail follows the scan: a hidden tx that spends a
    /// coin the scan has not found yet looks like a stranger's, so only
    /// heights up to the stored marker are planned, and none while the scan is
    /// paused.
    ///
    /// P6-X98 (X69f review C1): while a growth floor stands, the tail above it
    /// waits for the re-check, which may find coins its blocks spend. A waiting
    /// tx's range does not wait: it is read now, and once more when the floor
    /// is gone.
    pub fn plan_hidden_catchup(&mut self) -> Result<HiddenCatchupPlan, CoreError> {
        let owed = self.owed_floor()?;
        if owed.is_none()
            && let Some(from) = self.hidden_reread_from.take()
        {
            self.hidden_fetched.retain(|h| *h < from);
            self.uncheck_tail(from);
        }
        self.extend_catchup();
        let waiting = self.waiting_hidden()?;
        let mut heights: BTreeSet<u64> = BTreeSet::new();
        if !waiting.is_empty() {
            let mut froms = Vec::with_capacity(waiting.len());
            for (id, _tx) in &waiting {
                let start = match self.hidden_start.get(id) {
                    Some(&s) => s,
                    // Seen before this session: its stored first sight may
                    // bound the range tighter than the wallet floor — a tx
                    // cannot be mined before it was first seen.
                    None => self.first_sight_start(self.tip.height, id),
                };
                // seen this session: it was NOT mined at or below its
                // first-sight tip, so its range starts there; seen before
                // this session: from the wallet floor or its first sight,
                // whichever is higher.
                froms.push(start);
            }
            let from = froms.into_iter().min().unwrap_or(0);
            for h in from..=self.tip.height {
                heights.insert(h);
            }
        }
        // P4-B1-F6 decision 1: the full-block tail of the scan range —
        // frozen at this session's scan start.
        if let Some((floor, base_tip)) = self.catchup_range {
            let mut last = owed.map_or(base_tip, |floor| floor.min(base_tip));
            if self.hidden_list.is_some() && !self.fast_restored {
                if rl_spv::scan::scanner::scan_paused() {
                    last = 0;
                } else if self.wallet_db.is_some() {
                    last = last.min(self.stored_marker().unwrap_or(0));
                }
            }
            heights.extend(
                self.tail_heights(floor, base_tip, self.tail_checked)
                    .take_while(|h| *h <= last),
            );
            let gap = base_tip.saturating_sub(floor);
            if self.hidden_list.is_none() && gap > self.catchup_window && !self.catchup_warned {
                self.catchup_warned = true;
                self.emit(Event::Warning(CoreWarning::Message(format!(
                    "hidden-tx catch-up: the catch-up gap of {gap} blocks exceeds the \
                     full-block window of {} blocks; hidden payments in heights \
                     {}..={} stay unchecked — a fast restore (`restore --fast`, Electrum) \
                     covers them",
                    self.catchup_window,
                    floor + 1,
                    base_tip - self.catchup_window
                ))));
            }
        }
        // P4F-15 (finding 031): the round's shared store — read-only
        // here; the pool keeps it warm for the next pass instead of
        // re-opening (and re-reading the dat) per pass.
        let out = match self.chain_dir.as_ref() {
            Some(dir) => rl_spv::live::shared_store::SharedStore::for_dir(dir)
                .with_store(|store| {
                    let mut out = Vec::with_capacity(heights.len());
                    for h in heights {
                        if self.hidden_fetched.contains(&h) {
                            continue;
                        }
                        let Some(raw) = store.dat.raw_at(h) else {
                            eprintln!("hidden-catchup: height {h}: no stored header; skipping (will retry)");
                            continue;
                        };
                        let Ok(hdr) = BlockHeader::decode(&mut Decoder::new(&raw)) else {
                            eprintln!("hidden-catchup: height {h}: undecodable stored header; skipping");
                            continue;
                        };
                        out.push((h, hdr.hash()));
                    }
                    out
                })
                .ok(),
            None => None,
        };
        let out = out.unwrap_or_default();
        let first = match &self.hidden_list {
            Some(list) => out
                .partition_point(|(h, _)| *h <= list.end())
                .min(list.len().saturating_add(HIDDEN_SLICE))
                .max(HIDDEN_SLICE),
            None => HIDDEN_SLICE,
        };
        Ok(HiddenCatchupPlan {
            heights: out,
            first,
        })
    }

    /// P4-B1-F5 decision 3 + P4-B1-F6 decision 3: prove the fetched
    /// blocks against the STORED headers' roots and book what they hold:
    /// every waiting hidden txid they contain, plus every hidden tx that
    /// pays a watched hash160 (plain P2PKH or the P2PKH prefix of an
    /// asset script) or spends a watched outpoint — the hidden payments
    /// the wallet never saw (F6). Both are booked as
    /// [`LedgerEvent::Mined`] at the stored height and hash; a tx already
    /// Mined is not applied again. Returns how many txs were confirmed
    /// on this pass.
    ///
    /// * a block that fails [`verify_full_block`] (or a `None` — a silent
    ///   peer) leaves its height UNfetched: it is retried on another
    ///   endpoint next pass;
    /// * a verified block marks its height fetched and applies
    ///   [`LedgerEvent::Mined`] at the stored height and hash for every
    ///   waiting hidden txid it contains (plus `own.mined`) and every
    ///   watched hidden tx it holds;
    /// * normal-type txs in a fetched block are skipped — the filtered
    ///   blocks already cover them;
    /// * a failed check NEVER aborts sync (decision 3) — it only skips the
    ///   block, and logs the endpoint and height only (rule 8).
    ///
    /// Production runs [`Self::catch_up_hidden_batch`], which also keeps the
    /// wallet's address rows and window up; this one books with the watch as
    /// it stands.
    pub fn apply_hidden_catchup(
        &mut self,
        fetched: &[(u64, Hash256, Option<Block>)],
    ) -> Result<usize, CoreError> {
        let proven = self.prove_hidden(fetched);
        let members = self.watch_members.clone();
        self.book_hidden(&proven, &members)
    }

    /// P6-AS7 (A7 review C6): [`Self::apply_hidden_catchup`] for the open
    /// wallet. The ledger keeps an output only for an address that has a
    /// row, and after a restore an address that only hidden txs paid (the
    /// change of a create, a mint or a future) has none: the payees are
    /// marked first, as the scan and `resolve_withheld` do, again
    /// with the grown window until the batch pays no new address.
    ///
    /// A mark that grows the window and a hidden tx the wallet did not know
    /// both leave the growth floor one below the lowest such block, before
    /// anything is booked: a later block may pay a new address or spend a
    /// coin booked here, and the scan ran without either in its filter. An
    /// address is handed out, and a coin spent, only after the block that
    /// is found here, so nothing below it is owed (P6-X69f: that holds because
    /// at most 20 unused addresses are handed out ahead, inside the 50 gap; 30
    /// or more paid only by hidden txs below the tail would break it).
    /// When the window grew, or a floor stood before this batch, the blocks
    /// from there up are read once more after the re-check (P6-X98): one may
    /// spend a coin only the re-check finds. That ends: the second read runs
    /// with no floor, so only a window that grows again asks for a third. The
    /// side's filter grows with the next round's re-check
    /// (`recheck_grown_range` adopts the stored window): this pass runs inside
    /// the catch-up's own runtime, where the side must not be asked to dial.
    pub fn catch_up_hidden_batch(
        &mut self,
        wallet: &impl WalletWatch,
        fetched: &[(u64, Hash256, Option<Block>)],
    ) -> Result<usize, CoreError> {
        if let Some(floor) = self.owed_floor()? {
            self.owe_hidden_reread(floor.saturating_add(1));
        }
        let proven = self.prove_hidden(fetched);
        let waiting: HashSet<Txid> = self
            .waiting_hidden()?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mut marked: HashSet<Hash160> = HashSet::new();
        let mut owed: Option<u64> = None;
        let mut grew = false;
        let members = loop {
            let watch = wallet.watch().map_err(Self::map_side)?;
            let members: HashSet<Hash160> = watch.hash160s.iter().copied().collect();
            let mut payees: Vec<Hash160> = Vec::new();
            let mut lowest: Option<u64> = None;
            for (height, _, tx) in self.hidden_relevant(&proven, &members)? {
                lowest = Some(lowest.map_or(height, |l| l.min(height)));
                if !waiting.contains(&tx.txid()) {
                    owed = Some(owed.map_or(height, |o| o.min(height)));
                }
                for out in &tx.outputs {
                    if let Some(h) = Self::payout_hash160(&out.script)
                        && members.contains(&h)
                        && marked.insert(h)
                    {
                        payees.push(h);
                    }
                }
            }
            let Some(lowest) = lowest.filter(|_| !payees.is_empty()) else {
                break members;
            };
            self.mark_payees(wallet, &payees, Some(lowest.saturating_sub(1)))?;
            let grown = wallet.watch().map_err(Self::map_side)?;
            if watch_gained(&watch, &grown) {
                grew = true;
                owed = Some(owed.map_or(lowest, |o| o.min(lowest)));
            }
        };
        if let Some(from) = owed {
            if grew {
                self.owe_hidden_reread(from);
            }
            self.note_growth_floor(from.saturating_sub(1))?;
            // An earlier batch read its blocks without what this one found.
            let here: HashSet<u64> = proven.iter().map(|(h, _, _)| *h).collect();
            self.hidden_fetched
                .retain(|h| *h < from || here.contains(h));
            self.uncheck_tail(from);
        }
        let confirmed = self.book_hidden(&proven, &members)?;
        // Not settled until that re-check ran: the next round says so again.
        if owed.is_some() && self.scan_owes(0).is_some() {
            self.emit_steady(0);
        }
        Ok(confirmed)
    }

    /// P6-X123: one slice of a pass ([`run_hidden_slices`]):
    /// [`Self::catch_up_hidden_batch`], and whether a growth floor stands now
    /// (the tail above it waits for the re-check: the pass ends).
    pub fn catch_up_hidden_slice(
        &mut self,
        wallet: &impl WalletWatch,
        fetched: &[(u64, Hash256, Option<Block>)],
    ) -> Result<(usize, bool), CoreError> {
        let confirmed = self.catch_up_hidden_batch(wallet, fetched)?;
        Ok((confirmed, self.owed_floor()?.is_some()))
    }

    /// The end of a pass. P4-B1-F11 decision 2: persist what it left unfetched
    /// (the per-batch writes already track it; this covers a pass whose
    /// batches all failed and never applied). P6-X123 (mainnet): the pass that
    /// read the last unread blocks settles what the rounds had to leave owed,
    /// without waiting for the next one.
    pub fn end_hidden_pass(&mut self) {
        self.persist_catchup_unchecked();
        if self.hidden_list.is_none() || self.pump_uncovered || self.tail_owed() {
            return;
        }
        if self.scan_sync_owed {
            self.emit_steady(self.tip.height);
        }
        self.note_settled();
    }

    /// The fetched blocks that their STORED headers prove, in the order
    /// given (the plan's: by height).
    fn prove_hidden<'b>(
        &self,
        fetched: &'b [(u64, Hash256, Option<Block>)],
    ) -> Vec<(u64, Hash256, &'b Block)> {
        // P4F-15 (finding 031): the round's shared store — read-only
        // per height: the warm pool makes each lookup a buffer read, not
        // an open.
        let pool = self
            .chain_dir
            .as_ref()
            .map(|dir| rl_spv::live::shared_store::SharedStore::for_dir(std::path::Path::new(dir)));
        let mut proven = Vec::with_capacity(fetched.len());
        for (height, block_hash, block) in fetched {
            // Decoded INSIDE the pool's handle (a `raw_at` byte slice
            // cannot outlive the call).
            let decoded: Option<Result<BlockHeader, String>> = pool
                .as_ref()
                .and_then(|p| {
                    p.with_store(|st| {
                        let raw = st.dat.raw_at(*height)?;
                        Some(
                            BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|e| e.to_string()),
                        )
                    })
                    .ok()
                })
                .flatten();
            let stored = match decoded {
                Some(Ok(hdr)) => hdr,
                Some(Err(e)) => {
                    eprintln!(
                        "hidden-catchup: height {height}: undecodable stored header ({e}); will retry"
                    );
                    continue;
                }
                None => {
                    eprintln!("hidden-catchup: height {height}: no stored header; will retry");
                    continue;
                }
            };
            let block = match block {
                Some(b) => b,
                None => {
                    eprintln!(
                        "hidden-catchup: height {height}: no block served (silent peer); will retry"
                    );
                    continue;
                }
            };
            match verify_full_block(block, stored.merkle_root) {
                Ok(()) => {}
                Err(e) => {
                    eprintln!("hidden-catchup: height {height}: bad block ({e:?}); will retry");
                    continue;
                }
            }
            proven.push((*height, *block_hash, block));
        }
        proven
    }

    /// The hidden txs of `proven` that are the wallet's and not in a block
    /// yet in its ledger: they pay an address of `members`, or spend a
    /// watched outpoint or an output of an earlier one of them.
    fn hidden_relevant<'b>(
        &self,
        proven: &[(u64, Hash256, &'b Block)],
        members: &HashSet<Hash160>,
    ) -> Result<Vec<(u64, Hash256, &'b RawTx)>, CoreError> {
        let mut paid: HashSet<OutPoint> = HashSet::new();
        let mut out = Vec::new();
        let Some(ledger) = &self.ledger else {
            return Ok(out);
        };
        for (height, block_hash, block) in proven {
            for tx in &block.transactions {
                // Normal-type txs: the filtered blocks already cover them.
                if !tx.hidden_from_filtered_blocks() {
                    continue;
                }
                let spends = tx.inputs.iter().any(|i| {
                    paid.contains(&OutPoint {
                        txid: i.prev_out.txid,
                        vout: i.prev_out.vout,
                    })
                });
                if !spends && !self.watches_with(tx, members) {
                    continue;
                }
                let txid = tx.txid();
                for (vout, o) in tx.outputs.iter().enumerate() {
                    if Self::payout_hash160(&o.script).is_some_and(|h| members.contains(&h)) {
                        paid.insert(OutPoint {
                            txid,
                            vout: vout as u32,
                        });
                    }
                }
                if matches!(
                    ledger.status_of(&txid).map_err(map_ledger)?,
                    Some(TxStatus::Confirmed | TxStatus::Final)
                ) {
                    continue;
                }
                out.push((*height, *block_hash, tx));
            }
        }
        Ok(out)
    }

    /// Book what `proven` holds (see [`Self::apply_hidden_catchup`]).
    fn book_hidden(
        &mut self,
        proven: &[(u64, Hash256, &Block)],
        members: &HashSet<Hash160>,
    ) -> Result<usize, CoreError> {
        let waiting = self.waiting_hidden()?;
        let waiting_ids: HashSet<Txid> = waiting.iter().map(|(id, _)| *id).collect();
        let relevant = self.hidden_relevant(proven, members)?;
        let mut confirmed = 0usize;
        for (height, block_hash, block) in proven {
            self.hidden_fetched.insert(*height);
            // F2 invariant: the verified header time lands before `Mined`.
            // P6-X123: a block with nothing to book needs none (each is a
            // write of its own, and the list is thousands of blocks).
            if relevant.iter().any(|(h, _, _)| h == height)
                || (!waiting.is_empty()
                    && block
                        .transactions
                        .iter()
                        .any(|t| waiting_ids.contains(&t.txid())))
            {
                self.note_verified_header_time(*height, *block_hash)?;
            }
            for (id, tx) in &waiting {
                if block.transactions.iter().any(|t| t.txid() == *id) {
                    self.apply_ledger(&LedgerEvent::Mined {
                        tx: tx.clone(),
                        height: *height,
                        block_hash: *block_hash,
                    })?;
                    self.own.mined(*id);
                    confirmed += 1;
                }
            }
            // P4-B1-F6 decision 3: hidden txs the wallet does NOT know —
            // a full block shows what the filtered blocks never did. A
            // match is booked exactly like a scanned tx (`Mined` at the
            // stored height and hash); a tx already Mined (an earlier
            // pass or session) is not applied again.
            for (_, _, t) in relevant.iter().filter(|(h, _, _)| h == height) {
                if waiting_ids.contains(&t.txid()) {
                    continue;
                }
                self.apply_ledger(&LedgerEvent::Mined {
                    tx: (*t).clone(),
                    height: *height,
                    block_hash: *block_hash,
                })?;
                confirmed += 1;
            }
        }
        // P4-B1-F11 decision 2: persist what the batch left unfetched —
        // the last batch of a pass writes the post-pass state (a cut-short
        // pass leaves the remainder set for the next session), and a pass
        // that fetched the whole tail clears the key.
        self.persist_catchup_unchecked();
        Ok(confirmed)
    }

    /// P6-A2m: end-of-scan resolution of the withheld list — P3-H7's
    /// cap must not turn the designed 2 % bloom false positives (PLAN
    /// §3.11/§5.8) into a whole-range rescan tax on every launch of an
    /// already-synced wallet: a month of history yields many FPs, and
    /// any whose bytes a pruned peer cannot serve land in `withheld`
    /// and pin the resume point near the scan base (a full rescan at
    /// every start).
    ///
    /// After a clean scan, each height that still holds a withheld
    /// `(txid, height)` fetches that one full block on the hidden-tx
    /// catch-up path (P5 F4/F5/F6: the [`HiddenBlockFetcher`] over the
    /// wired peers, proved against the stored header's merkle root by
    /// [`verify_full_block`]) and the tx is classified locally:
    /// - pays or spends watched material: a genuine withheld payment —
    ///   book it (`Mined` at the stored height). P6-X69: it then leaves
    ///   the list like a false positive (it is booked from a verified
    ///   block; nothing is left to re-ask), and the pass's growth floor is
    ///   stored so the booked coin's later spends get their check;
    /// - present but unrelated: a false positive — drop it, so the
    ///   persisted resume point reaches the scan's tip;
    /// - no endpoint served the block (or it fails verification): keep
    ///   every entry at that height — the safe default.
    ///
    /// Best-effort like the catch-up pass: no fetcher or chain dir
    /// (standalone test runtimes) leaves the list untouched — the cap
    /// then applies exactly as P3-H7 designed it — and the list is
    /// committed only after the whole pass, so a mid-pass error leaves
    /// the original (capped) state in place. Never runs while the scan
    /// is paused.
    ///
    /// P6-X120: at most `SLICE` blocks are held at a time. A pause or a
    /// closing app ends it between two slices; the heights not looked at
    /// keep their cap.
    ///
    /// P6-X19 (X19-R finding 2): `floor` is the scanning pass's growth
    /// floor (`start - 1`): a booked payment's mark that grows the window
    /// stores it ([`Self::mark_payees`]). The re-check passes its own floor
    /// (review r1 C2): the mark's floor write is what empties the cursor.
    fn resolve_withheld(
        &mut self,
        wallet: &impl WalletWatch,
        withheld: &mut Vec<(Hash256, u64)>,
        floor: Option<u64>,
    ) -> Result<(), CoreError> {
        // P6-X69: nor while the app is closing (no block fetch on the way
        // out; the list keeps its cap).
        if withheld.is_empty()
            || rl_spv::scan::scanner::scan_paused()
            || rl_spv::scan::scanner::stop_requested()
        {
            return Ok(());
        }
        let Some(fetcher) = self.hidden_fetcher.clone() else {
            return Ok(());
        };
        let Some(dir) = self.chain_dir.clone() else {
            return Ok(());
        };
        // One fetch per distinct withheld height; the stored header hash
        // is the fetch key (the same plan shape as `plan_hidden_catchup`).
        let mut heights: BTreeSet<u64> = BTreeSet::new();
        for (_, h) in withheld.iter() {
            heights.insert(*h);
        }
        let pool = rl_spv::live::shared_store::SharedStore::for_dir(&dir);
        let mut plan: Vec<(u64, Hash256)> = Vec::new();
        // Review r1 C7: the heights left out of the plan. Their entries go
        // to `survivors` below; before, they were dropped whenever any
        // other height was planned, against the comment here.
        let mut unplanned: BTreeSet<u64> = BTreeSet::new();
        for h in heights {
            let Some(raw) = pool.with_store(|st| st.dat.raw_at(h)).ok().flatten() else {
                // No stored header at that height: nothing to verify a
                // block against — keep the entries (the cap stands).
                unplanned.insert(h);
                continue;
            };
            let Ok(hdr) = BlockHeader::decode(&mut Decoder::new(&raw)) else {
                unplanned.insert(h);
                continue;
            };
            plan.push((h, hdr.hash()));
        }
        if plan.is_empty() {
            return Ok(());
        }
        // The driver's small-runtime seam (P3-B4-9 item 3): never inside
        // a tokio context — startup runs on the driver's plain thread,
        // the same shape as the catch-up pass' `block_on`.
        let rt = crate::driver::small_runtime()
            .map_err(|e| CoreError::Other(format!("scan-resolve: {e}")))?;
        // P6-F014b: a whole slice in ONE fetch — `fetch_full_blocks`
        // spreads the 16-block chunks across the wired peers
        // concurrently (one kept-open connection per peer), so the
        // scan-resolve pass no longer pays one handshake per chunk. The
        // step slot keeps the scan line honest while it runs
        // (finding 014 item 5).
        // P6-X120: 2,900 blocks in one fetch held 1.3 GB.
        const SLICE: usize = 128;
        let step = format!(
            "checking {} withheld transactions",
            group_digits(withheld.len() as u64)
        );
        let mut survivors: Vec<(Hash256, u64)> = withheld
            .iter()
            .filter(|(_, h)| unplanned.contains(h))
            .cloned()
            .collect();
        let mut dropped = 0usize;
        let mut booked = 0usize;
        for slice in plan.chunks(SLICE) {
            if rl_spv::scan::scanner::scan_paused() || rl_spv::scan::scanner::stop_requested() {
                let low = slice.first().map_or(u64::MAX, |(h, _)| *h);
                survivors.extend(
                    withheld
                        .iter()
                        .filter(|(_, h)| *h >= low && !unplanned.contains(h))
                        .cloned(),
                );
                break;
            }
            set_sync_step(Some(step.clone()));
            nudge_sync_progress();
            let fetched: Vec<(u64, Hash256, Option<Block>)> = rt.block_on(async {
                let hashes: Vec<Hash256> = slice.iter().map(|(_, h)| *h).collect();
                let results = fetcher.fetch_many(&hashes, None).await;
                let mut out = Vec::with_capacity(slice.len());
                for ((height, hash), result) in slice.iter().zip(results) {
                    match result {
                        Ok(block) => out.push((*height, *hash, Some(block))),
                        Err(e) => {
                            // endpoint + height only (rule 8): the height
                            // stays unresolved — the cap stands for it.
                            eprintln!("scan-resolve: {e} (height {height})");
                        }
                    }
                }
                out
            });
            set_sync_step(None);
            nudge_sync_progress();
            for (height, block_hash) in slice {
                let Some(block) = fetched
                    .iter()
                    .find(|(h, _, _)| h == height)
                    .and_then(|(_, _, b)| b.as_ref())
                else {
                    // No endpoint served the block: the safe default — every
                    // withheld entry at this height stays under the cap.
                    survivors.extend(withheld.iter().filter(|(_, h)| h == height).cloned());
                    continue;
                };
                // Decoded INSIDE the pool's handle (a `raw_at` byte slice
                // cannot outlive the call).
                let Some(root) = pool
                    .with_store(|st| {
                        let raw = st.dat.raw_at(*height)?;
                        let hdr = BlockHeader::decode(&mut Decoder::new(&raw)).ok()?;
                        Some(hdr.merkle_root)
                    })
                    .ok()
                    .flatten()
                else {
                    survivors.extend(withheld.iter().filter(|(_, h)| h == height).cloned());
                    continue;
                };
                if let Err(e) = verify_full_block(block, root) {
                    eprintln!(
                        "scan-resolve: height {height}: block failed verification ({e:?}); the cap stands"
                    );
                    survivors.extend(withheld.iter().filter(|(_, h)| h == height).cloned());
                    continue;
                }
                for (txid, h) in withheld.iter().filter(|(_, hh)| hh == height).cloned() {
                    let Some(tx) = block.transactions.iter().find(|t| t.txid() == txid) else {
                        // PMT-verified yet absent from its own verified block
                        // (the stored header no longer matches the chain):
                        // treat it as unserved — the cap stands.
                        survivors.push((txid, h));
                        continue;
                    };
                    if !self.watches(tx) {
                        // Served and unrelated: the bloom false positive the
                        // filter is designed for (2 % by default) — drop it;
                        // it caps nothing.
                        dropped += 1;
                        continue;
                    }
                    // A genuine withheld payment: the bytes arrived. Book it
                    // exactly like a hidden-catch-up find (P4-B1-F6 decision
                    // 3) and keep it withheld — the cap and the warning stand
                    // (F20 intact), and the next sync re-asks it.
                    self.note_verified_header_time(h, *block_hash)?;
                    // The batch loop's order: the paid-address rows persist
                    // BEFORE the booking (P5-A0-F3).
                    let mut seen: Vec<Hash160> = Vec::new();
                    for out in &tx.outputs {
                        if let Some(hh) = Self::payout_hash160(&out.script)
                            && self.watch_members.contains(&hh)
                            && !seen.contains(&hh)
                        {
                            seen.push(hh);
                        }
                    }
                    self.mark_payees(wallet, &seen, floor)?;
                    let already = self
                        .ledger
                        .as_ref()
                        .and_then(|l| l.status_of(&tx.txid()).ok())
                        .flatten();
                    if !matches!(already, Some(TxStatus::Confirmed) | Some(TxStatus::Final)) {
                        self.apply_ledger(&LedgerEvent::Mined {
                            tx: tx.clone(),
                            height: h,
                            block_hash: *block_hash,
                        })?;
                        booked += 1;
                    }
                    // P6-X69 (the cap rule): read from its merkle-verified
                    // full block and booked (or Confirmed/Final already), the
                    // entry is settled and caps nothing. The marker means
                    // "everything at or below is scanned and booked", and it
                    // is. Before, one such payment made every round and every
                    // start scan again from its height, for good.
                }
            }
        }
        // P6-X69: a coin booked here is a watch gain no batch saw: its
        // later spends are owed a check from the pass's floor up.
        if booked > 0
            && let Some(f) = floor
        {
            self.note_growth_floor(f)?;
        }
        if dropped > 0 || booked > 0 {
            eprintln!(
                "scan-resolve: {booked} withheld payment(s) booked from full blocks, \
                 {dropped} false positive(s) dropped, {} kept",
                survivors.len()
            );
        }
        *withheld = survivors;
        Ok(())
    }

    /// P6-G09 (finding 058): the diff part of [`Self::mark_address_used`] —
    /// `after` minus the stored watch, adopt the grown set, and hand it to
    /// the SPV side (`filteradd` + cover the extra range, A4). Returns the
    /// elements added. Split out so the in-slot free function
    /// [`spv_mark_address_used`] can apply a growth it computed itself on
    /// the runtime the closure already holds — without re-entering
    /// [`crate::core::with_runtime`] through [`RuntimeWatch`] (the slot
    /// mutex is non-reentrant; that re-entry froze the calling thread).
    pub(crate) fn apply_grown_watch(
        &mut self,
        after: WatchSet,
    ) -> Result<Vec<WatchElement>, CoreError> {
        let before = self.watch.clone();
        let added = diff_watch(&before, &after);
        self.set_watch(after);
        if !added.is_empty() {
            self.side
                .extend_watch(&self.watch)
                .map_err(Self::map_side)?;
        }
        Ok(added)
    }

    /// An address was used: extend the gap window (spec 13), refresh the
    /// watch set and hand the grown set to the SPV side (`filteradd` +
    /// cover the extra range, A4). Returns the elements added.
    pub fn mark_address_used(
        &mut self,
        wallet: &impl WalletWatch,
        internal: bool,
        index: u32,
    ) -> Result<Vec<WatchElement>, CoreError> {
        wallet.mark_used(internal, index).map_err(Self::map_side)?;
        let after = wallet.watch().map_err(Self::map_side)?;
        self.apply_grown_watch(after)
    }

    /// Feed one SPV fact: map it to a [`LedgerEvent`], apply it to the
    /// ledger (if one exists), and emit the matching API events.
    ///
    /// `Gone{txid}` maps to `Mined` only when the runtime holds the full
    /// bytes from its `Seen` cache, at the PROVEN block's height/hash
    /// (P3-H1: the stored header's — never the tip); otherwise it is a
    /// no-op — the scanner confirms such txs at scan time. A `Tip` that
    /// forks the stored chain rolls the ledger back to the fork first, as
    /// a side that omits the explicit `Reorg` cannot push the ledger past
    /// an abandoned chain (Fable F18): the fork point is where the new
    /// tip's ancestry — walked down through the header store — meets the
    /// stored tip's ancestry (the `tip_window` snapshot), and it
    /// is below the stored tip whenever the new branch replaces any of
    /// our blocks — not just when the height drops or a same-height hash
    /// differs.
    pub fn on_event(&mut self, ev: SpvEvent) -> Result<(), CoreError> {
        // P6-A2g (Fable 022 item 2): only a batch's own kinds join an open
        // scan batch — anything else closes it first (a batch is open only
        // inside `apply_scan_batch`, and the side hands a batch nothing
        // but ScanTx/ScanWarning/ScanDone; this keeps a batch that a
        // future caller leaves half-open from swallowing this event's
        // own emissions). P6-X27 (a4F F6, a4N F2): ScanWarning and ScanDone
        // (the last batch of every scan) stay inside it, so the batch's
        // marker still shares its transaction; neither defers an emission.
        let batch_kind = matches!(
            ev,
            SpvEvent::ScanTx { .. } | SpvEvent::ScanWarning { .. } | SpvEvent::ScanDone
        );
        if self.scan_batch.is_some() && !batch_kind {
            self.flush_scan_batch()?;
        }
        match ev {
            SpvEvent::Tip {
                height,
                hash,
                pow_verified_through,
                chainlocked_height,
                agreed,
            } => {
                // P4-A4-F1: a tip whose (height, hash) equals ours is the
                // SAME chain — it can never be a reorg, so skip the
                // ancestry walk: it would meet the stored ancestry at the
                // tip itself at best, and with an empty `tip_window` it
                // would reach the store's base and report a fork there —
                // rolling the whole ledger back on every plain sync
                // (the pump re-emits the current tip each steady round).
                // The event still applies below: it may carry a newer
                // `chainlocked_height` or `pow_verified_through`.
                let same_chain = (height, hash) == (self.tip.height, self.tip.hash);
                // Fable F18: place the new tip by ancestry. Some(f) =
                // the meeting point with the stored tip's ancestry;
                // None = no header store / the store has not reached
                // this tip — fall back to the height/hash heuristic
                // (lower height, or a different hash at the same
                // height), which the walk subsumes.
                let fork = if same_chain {
                    Some(height)
                } else {
                    self.ancestry_fork(height, hash)
                };
                let reorg = !same_chain
                    && self.tip.height > 0
                    && match fork {
                        Some(f) => f < self.tip.height,
                        None => {
                            height < self.tip.height
                                || (height == self.tip.height && hash != self.tip.hash)
                        }
                    };
                // Roll back above the meeting point (the heuristic's
                // `height` when the walk could not run).
                let fork_height = fork.unwrap_or(height);
                // Capture the txids the rollback will return to Pending
                // before the ledger mutates their rows (row 492: a reorg
                // event yields `TxChanged` back to Pending).
                let rolled = if reorg {
                    self.rolled_back_txids(fork_height)?
                } else {
                    Vec::new()
                };
                self.tip = TipState {
                    height,
                    hash,
                    pow_verified_through,
                    chainlocked_height,
                    agreed,
                };
                if reorg {
                    self.reorg_fork = Some(fork_height);
                    // P6-X98: the blocks that replace these are unread.
                    self.hidden_reorged(fork_height);
                    self.apply_ledger(&LedgerEvent::Reorg { fork_height })?;
                    self.emit_rolled(&rolled, &|_| true);
                }
                // Fable F18: snapshot the (possibly new) stored chain's
                // tip ancestry for the next tip's ancestry walk.
                self.rebuild_tip_window();
                // P4-B1-F2: note the tip header's verified time before the
                // ledger sees the tip — a mismatch (reorg at the same height
                // vs the stored header) is a silent no-op.
                self.note_verified_header_time(height, hash)?;
                self.apply_ledger(&LedgerEvent::Tip {
                    height,
                    pow_verified_through,
                    chainlocked_height,
                })?;
                self.emit(Event::Tip {
                    height: height as u32,
                    hash,
                    chainlocked: chainlocked_height == Some(height),
                    agreed,
                });
                if self.appear_round {
                    // P6-X52a (X34 review A-C3): the appeared wallet's
                    // scan (or its hold) speaks after this event.
                    // P6-X45b (X52a review C3): when its first batch fails
                    // or is paused, the side's scan step finishes the scan
                    // in a later round and sends no Sync of its own, so
                    // that round owes one (see `scan_sync_owed`).
                    self.scan_sync_owed = true;
                    self.emit_sync(SyncPhase::Scanning, 0, height, None);
                } else {
                    // P6-X69: steady only when the scan is. A marker at
                    // the round's previous tip is not behind: this round's
                    // scan step adds the new blocks.
                    let behind = self.round_prev_tip.map_or(0, |p| p.min(height));
                    self.emit_steady(behind);
                }
            }
            SpvEvent::Reorg { fork_height } => {
                let rolled = self.rolled_back_txids(fork_height)?;
                if fork_height < self.tip.height {
                    self.tip.height = fork_height;
                }
                // P6-X45b (X45 review C3): the PoW frontier comes down with
                // the tip, as the ledger's own reorg rule lowers its copy.
                // `finality_recovered` writes this field back to the ledger
                // and no new `Tip` comes before the next block, so a
                // frontier left above the fork could return there. (The
                // hand-over's `.min` in `hand_tip_to_attached_ledger` stays,
                // harmless: it also covers a tip state set any other way.)
                self.tip.pow_verified_through = self.tip.pow_verified_through.min(fork_height);
                self.hidden_reorged(fork_height);
                self.apply_ledger(&LedgerEvent::Reorg { fork_height })?;
                self.emit_rolled(&rolled, &|_| true);
            }
            SpvEvent::ScanTx {
                tx,
                height,
                block_hash,
                txid,
            } => {
                // A scan-delivered tx is mined by definition; it also
                // settles any own broadcast of the same txid.
                // P6-X162: the id arrived with the event (computed once on
                // the bytes as they arrived) — every step below uses it
                // instead of re-hashing the tx.
                self.own.mined(txid);
                // P6-X64b (X64-DIAG Fix 1): a bloom false positive — a tx
                // that cannot touch the wallet (no row for it, pays
                // nothing, spends nothing) — costs no ledger write, no
                // header-times rewrite and no change-counter bump: the
                // counter rebuilds the cached watch set, and a full-scan
                // round delivers one of these per non-matching tx. The
                // check IS the apply's own early return (the one shared
                // `would_book_on` in the ledger), so a real wallet tx in
                // the scanned range is never skipped — a spend of a coin
                // booked earlier in the same batch (shared transaction)
                // is seen and books with the block's time.
                let Some(ledger) = self.ledger.as_ref() else {
                    return Ok(());
                };
                if !ledger.would_book_id(&tx, txid).map_err(map_ledger)? {
                    return Ok(());
                }
                // P4-B1-F2: record the confirming block's verified time
                // first, so the ledger's `Mined` stores it (a restore's
                // time-locked coin then matures by chain clock, not wall
                // clock).
                self.note_verified_header_time(height, block_hash)?;
                self.apply_ledger_id(
                    &LedgerEvent::Mined {
                        tx,
                        height,
                        block_hash,
                    },
                    Some(txid),
                )?;
            }
            SpvEvent::Seen { tx, peers, txid } => {
                // P6-X162: the id arrived with the event (computed once on
                // the wire bytes) — no re-hash on the mempool path either.
                let id = txid;
                self.mempool_txs.insert(id, tx.clone());
                self.own.mark_seen(id, (self.clock)());
                // P4-B1-F5 decision 2: an incoming hidden tx first seen
                // here (a relayer, not ours) starts its range at this tip.
                if tx.hidden_from_filtered_blocks() {
                    self.hidden_start.entry(id).or_insert(self.tip.height);
                }
                self.apply_ledger_id(&LedgerEvent::SeenUnconfirmed { tx, peers }, Some(id))?;
            }
            SpvEvent::SeenByOnePeer { txid } => {
                // P6-V43 (finding 049): say why the row stays Unverified,
                // once per tx and only while it does (a lock or a second
                // relay may have moved it on; a false positive has no row).
                if self.one_peer_hinted.contains(&txid) {
                    return Ok(());
                }
                let status = self
                    .ledger
                    .as_ref()
                    .map(|l| l.status_of(&txid).map_err(map_ledger))
                    .transpose()?;
                if matches!(status, Some(Some(TxStatus::Unverified))) {
                    self.one_peer_hinted.insert(txid);
                    self.emit(Event::Warning(CoreWarning::Message(
                        ONE_PEER_HINT.to_string(),
                    )));
                }
            }
            SpvEvent::Locked { txid } => {
                // P5-FX-017b (Fable 017 D2): while the finality chain is
                // down an unverifiable lock isn't a lock — the row stays
                // Pending (or counts confirmations); the side re-delivers
                // the lock once the chain recovers.
                if self.finality_down {
                    return Ok(());
                }
                // An IS lock only advances a live mempool row, and it can
                // arrive while the row is not yet `Pending`: the quorum
                // signs as soon as it sees the tx, so the second peer's
                // `Seen` may still be behind (regtest delivers exactly
                // that order). The quorum-verified lock counts as the
                // second confirmation source — promote Unverified →
                // Pending first. A row already past `Pending` (a later
                // sync process re-delivers the lock for a tx still in the
                // mempool) or no row at all (a bloom false positive never
                // created one: `on_seen` drops it as not relevant) is
                // noise, same as a re-relay after mining. After a restart
                // the mempool cache is empty, so a replayed lock recovers
                // the tx from the ledger's stored `raw` instead (P3-B4-F1:
                // the row may be `Unverified` when process 1 exited after
                // a single `Seen`).
                let status = self
                    .ledger
                    .as_ref()
                    .map(|l| l.status_of(&txid).map_err(map_ledger))
                    .transpose()?;
                match status {
                    Some(Some(TxStatus::Unverified)) => {
                        let tx = self
                            .mempool_txs
                            .get(&txid)
                            .cloned()
                            .or_else(|| self.replayed_raw(&txid));
                        match tx {
                            Some(tx) => {
                                // P6-X162: the tx came out of the cache keyed
                                // by this txid — pass it through.
                                self.apply_ledger_id(
                                    &LedgerEvent::SeenUnconfirmed { tx, peers: 2 },
                                    Some(txid),
                                )?;
                                self.apply_ledger(&LedgerEvent::InstantLocked { txid })?;
                            }
                            None => {
                                // No raw bytes to promote with (no row,
                                // NULL/undecodable blob, failed read):
                                // warn and skip — an error here would
                                // make `cmd_sync` retry this lock forever
                                // on a row that cannot be promoted from
                                // this path.
                                self.emit(Event::Warning(CoreWarning::Message(format!(
                                    "lock {txid}: Unverified row has no stored raw tx; skipping the lock"
                                ))));
                            }
                        }
                    }
                    Some(Some(TxStatus::Pending)) => {
                        self.apply_ledger(&LedgerEvent::InstantLocked { txid })?;
                    }
                    _ => {}
                }
            }
            SpvEvent::Gone {
                txid,
                height,
                block_hash,
            } => {
                if let Some(tx) = self.mempool_txs.remove(&txid) {
                    self.own.mined(txid);
                    // Book at the PROVEN block (P3-H1): the stored header's
                    // height/hash — never the tip. A forged merkleblock
                    // can no longer make a tx Confirmed (the watcher only
                    // emits this for headers it has verified).
                    // P4-B1-F2: note that stored header's verified time
                    // first (it hashes to `block_hash` by construction of
                    // the proof — the check re-verifies it).
                    self.note_verified_header_time(height, block_hash)?;
                    // P6-X162: the event carries the mined txid — the tx came
                    // out of the cache keyed by it, so pass it through.
                    self.apply_ledger_id(
                        &LedgerEvent::Mined {
                            tx,
                            height,
                            block_hash,
                        },
                        Some(txid),
                    )?;
                }
            }
            SpvEvent::Conflict { txid, by } => {
                self.apply_ledger(&LedgerEvent::Conflict { txid, by })?;
            }
            SpvEvent::ScanWarning { message } => {
                self.emit(Event::Warning(CoreWarning::Message(message)));
            }
            SpvEvent::ScanDone => {
                // P7-S8-7 (item 4): the last batch of a scan — its marker
                // sits at the top, so its balance computation is never
                // throttled (see `flush_scan_batch`).
                self.batch_done = true;
            }
        }
        Ok(())
    }

    // -- plumbing ------------------------------------------------------------

    /// Each steady round notes the current tip's verified time in the
    /// ledger if it isn't recorded yet (P4-B1-F7, decision 2): a `Tip`
    /// whose stored header wasn't readable at event time (the dat row lags
    /// the event — F5E's silent no-op) is caught on the next round, which
    /// retries the store read through the hash-checked `note_verified_header_time`
    /// (never trust an unverified header).
    ///
    /// Once the ledger holds the tip's height the round is a no-op — the
    /// bounded `ledger.header_times` row ("height:time" pairs, ascending) is
    /// read straight from the wallet's settings; a missing or unparseable
    /// value counts as NOT recorded (record, don't skip — the safe
    /// direction). No chain dir or ledger (standalone runtimes): no-op.
    pub fn note_tip_time(&mut self) -> Result<(), CoreError> {
        let already = self.ledger.as_ref().is_some_and(|ledger| {
            let row = ledger
                .db()
                .conn()
                .query_row(
                    "SELECT value FROM settings WHERE key = 'ledger.header_times'",
                    params![],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten();
            row.is_some_and(|v| row_heights(&v).contains(&self.tip.height))
        });
        if already {
            return Ok(());
        }
        self.note_verified_header_time(self.tip.height, self.tip.hash)
    }

    /// Record the verified header time for `height` in the ledger (P4-B1-F2,
    /// decision 1): read the stored header at that height, and only when its
    /// hash equals `expected` (the event's block id — i.e. we actually
    /// verified THIS header) hand its `nTime` to
    /// [`Ledger::note_header_times`]. Then the futures time trigger follows
    /// the chain clock — `now` is capped by the newest recorded header time
    /// (`effective_now`) and a `Mined` stores the block's time, not the
    /// ingest wall clock — so on a regtest under `setmocktime` the wallet
    /// matures a time-locked coin with the node's `validateFutureCoin`, and
    /// after a restore a long-past lock does not re-lock for a full
    /// `lock_time`.
    ///
    /// Silent no-op when there is no chain dir or ledger (standalone test
    /// runtimes), when the store cannot be opened, when the height is not
    /// stored yet, or when the stored header does not hash to `expected`
    /// (stale or abandoned event — never trust an unverified header). A
    /// ledger error propagates: a corrupt DB fails the next ledger apply
    /// anyway, and failing sync loudly is the safe direction.
    fn note_verified_header_time(
        &mut self,
        height: u64,
        expected: Hash256,
    ) -> Result<(), CoreError> {
        let Some(time) = self.verified_header_time(height, expected) else {
            return Ok(());
        };
        let in_tx = self.batch_tx_open;
        let Some(ledger) = self.ledger.as_mut() else {
            return Ok(());
        };
        ledger
            .note_header_times(&[(height, time)])
            .map_err(map_ledger)?;
        // P6-V41a: autocommit outside a batch (its save and its counter
        // bump), part of the batch transaction inside one.
        if !in_tx {
            bump(|c| c.txs_committed += 2);
        }
        Ok(())
    }

    /// The time of the stored header at `height`, when its hash is `expected`
    /// (the half of [`Self::note_verified_header_time`] that reads).
    fn verified_header_time(&self, height: u64, expected: Hash256) -> Option<i64> {
        let dir = self.chain_dir.as_ref()?;
        // P4F-15 (finding 031): the round's shared store — one read
        // against the warm handle (no open per verified header); the
        // decode happens inside the handle (a `raw_at` slice cannot
        // outlive the call).
        let header = rl_spv::live::shared_store::SharedStore::for_dir(dir)
            .with_store(|store| {
                let raw = store.dat.raw_at(height)?;
                BlockHeader::decode(&mut Decoder::new(&raw)).ok()
            })
            .ok()
            .flatten()?;
        (header.hash() == expected).then_some(header.time as i64)
    }

    /// P6-X150: the block times of a batch's wallet txs, stored in ONE write
    /// at the start of the batch's transaction. Each event's own
    /// [`Self::note_verified_header_time`] then finds its time stored and
    /// writes nothing; it still writes for a tx that only an earlier event of
    /// the batch makes the wallet's. Outside a batch transaction this does
    /// nothing.
    fn note_batch_header_times(&mut self, events: &[SpvEvent]) -> Result<(), CoreError> {
        if !self.batch_tx_open {
            return Ok(());
        }
        let mut rows: Vec<(u64, i64)> = Vec::new();
        for ev in events {
            let SpvEvent::ScanTx {
                tx,
                height,
                block_hash,
                txid,
            } = ev
            else {
                continue;
            };
            let Some(ledger) = self.ledger.as_ref() else {
                return Ok(());
            };
            if rows.last().is_some_and(|(h, _)| h == height)
                // P6-X162: the carried id — no re-hash per event.
                || !ledger.would_book_id(tx, *txid).map_err(map_ledger)?
            {
                continue;
            }
            if let Some(time) = self.verified_header_time(*height, *block_hash) {
                rows.push((*height, time));
            }
        }
        match self.ledger.as_mut() {
            Some(ledger) => ledger.note_header_times(&rows).map_err(map_ledger),
            None => Ok(()),
        }
    }

    /// Apply one ledger event and emit its events (P3-B4-3):
    /// `BalanceChanged` after every apply (balances are always current),
    /// plus `TxChanged` for the single-txid events — read *after* the
    /// apply so the payload carries the new state. `Tip`/`Reorg` carry no
    /// per-tx summary (the reorg path emits one per rolled-back tx in
    /// `on_event`). P5-A3-F1: a `Tip` apply FLIPS Confirmed rows to Final
    /// (depth 6 + PoW coverage), so — mirroring the reorg path — the rows
    /// are enumerated *before* the apply and a `TxChanged` is emitted after
    /// it, only for the rows whose status actually changed (no per-block
    /// event per unchanged row, none at all when nothing flips).
    fn apply_ledger(&mut self, ev: &LedgerEvent) -> Result<(), CoreError> {
        self.apply_ledger_id(ev, None)
    }

    /// P6-X162: like [`Self::apply_ledger`] with the id computed once on
    /// the bytes as they arrived (the scan/live hot path). For the tx
    /// events it replaces every re-hash of the transaction in this funnel
    /// and in the ledger apply; `None` keeps the old behaviour.
    fn apply_ledger_id(&mut self, ev: &LedgerEvent, id: Option<Txid>) -> Result<(), CoreError> {
        let carried = id.filter(|_| {
            matches!(
                ev,
                LedgerEvent::SeenUnconfirmed { .. } | LedgerEvent::Mined { .. }
            )
        });
        let txid = match ev {
            LedgerEvent::SeenUnconfirmed { tx, .. }
            | LedgerEvent::OwnBroadcast { tx }
            | LedgerEvent::Mined { tx, .. } => Some(carried.unwrap_or_else(|| tx.txid())),
            LedgerEvent::InstantLocked { txid }
            | LedgerEvent::Conflict { txid, .. }
            | LedgerEvent::Dropped { txid }
            | LedgerEvent::OwnBroadcastUndone { txid } => Some(*txid),
            LedgerEvent::Tip { .. } | LedgerEvent::Reorg { .. } => None,
        };
        let Some(l) = &mut self.ledger else {
            return Ok(());
        };
        // P5-A3-F1: the rows this Tip may flip, read BEFORE the apply —
        // afterwards a flipped row reads Final and the flip is invisible
        // (same reason the reorg captures `rolled_back_txids` pre-apply).
        // Never open inside a scan batch (batches carry no `Tip`) — the
        // guard only keeps that impossible case from paying for the read.
        let tip_flips = if matches!(ev, LedgerEvent::Tip { .. }) && self.scan_batch.is_none() {
            Some(crate::queries::confirmed_txids(l)?)
        } else {
            None
        };
        // P6-X79: the unmined sends a `Mined` apply marks Conflicted (they
        // hold an input of the mined tx), read BEFORE the apply: the apply
        // releases their holds. The ledger decides; this only follows it.
        // P6-X162: the carried id when one came with the event.
        let mined_losers = match ev {
            LedgerEvent::Mined { tx, .. } => match txid {
                Some(id) => l.unmined_holders_id(tx, &id).map_err(map_ledger)?,
                None => l.unmined_holders(tx).map_err(map_ledger)?,
            },
            _ => Vec::new(),
        };
        l.apply_id(ev, carried).map_err(map_ledger)?;
        // P6-V41a: inside the batch transaction the apply is a savepoint
        // that commits with the batch; on its own it is one transaction.
        if !self.batch_tx_open {
            bump(|c| c.txs_committed += 1);
        }
        // P6-X79: a send that lost (a mined double spend, or a `Conflict`)
        // leaves the rebroadcast registry and the hidden-tx clock at once:
        // it is never re-sent, and the 48 h drop has nothing left to do.
        let conflict = match ev {
            LedgerEvent::Conflict { txid, .. } => Some(*txid),
            _ => None,
        };
        for id in mined_losers.iter().chain(conflict.as_ref()) {
            if self.own_row_conflicted(id) {
                self.own.drop(*id);
                self.hidden_start.remove(id);
            }
        }
        // P6-A2g (Fable 022 item 2): inside an open scan batch the ledger
        // apply still runs per event, but the balance computation and every
        // emission defer to the batch's close — one `BalanceChanged` per
        // batch instead of one per booked tx. The txid is remembered for
        // the closing `TxChanged` pass (summaries read AFTER all of the
        // batch's applies, so a row a later tx touched carries its final
        // state).
        if let Some(batch) = &mut self.scan_batch {
            if let Some(id) = txid {
                batch.push(id);
            }
            // P6-X79: the losers' new state rides the closing pass too.
            batch.extend(mined_losers);
            return Ok(());
        }
        // The mutable borrow above ends at `l.apply` (NLL), so the reads below
        // may run under a shared borrow: a `&self` helper may then run alongside
        // the shared `l` borrow (a live `&mut self.ledger` would exclude every
        // other `self` access).
        let Some(l) = &self.ledger else {
            return Ok(());
        };
        let b = l.balances().map_err(map_ledger)?;
        // P4-A7 (B4-R2 N1): gate the per-tx summary read on the row actually
        // existing. A bloom false positive's `Seen` drops the irrelevant tx in
        // `on_seen` (no row); reading a summary for a row that was never
        // created only warns ("event summary read: tx vanished…"). A relevant
        // `Seen` created a row, so its read still happens and emits TxChanged.
        let summary = txid
            .filter(|id| self.has_tx_row(id))
            .map(|id| crate::queries::summary_for(l, &id));
        // Clone the send handles: `l` is now a shared borrow of `self.ledger`,
        // so cloning the sibling fields is fine (the mutable phase is over).
        let bus = self.bus.clone();
        let plain = self.events.clone();
        send_ev(bus.as_ref(), &plain, Event::BalanceChanged(map_balances(b)));
        if let Some(res) = summary {
            match res {
                Ok(s) => send_ev(bus.as_ref(), &plain, Event::TxChanged(s)),
                Err(e) => send_ev(
                    bus.as_ref(),
                    &plain,
                    Event::Warning(CoreWarning::Message(format!("event summary read: {e}"))),
                ),
            }
        }
        // P5-A3-F1: the rows this tip flipped — read *after* the apply (the
        // summary carries the new state), emitted only for rows whose status
        // actually changed; `emit_rolled`'s loop, filtered. No event when
        // nothing flips.
        if let Some(ids) = tip_flips {
            self.emit_rolled(&ids, &|s| s.status != crate::api::TxStatus::Confirmed);
        }
        // P6-X79: each send this `Mined` apply marked Conflicted shows its
        // new state at once (its row is no longer "Unconfirmed 0/6").
        if !mined_losers.is_empty() {
            self.emit_rolled(&mined_losers, &|_| true);
        }
        Ok(())
    }

    /// One steady-round event outside a scan batch (step 1 and step 3 of
    /// [`Self::pump`]). P5-A0-F3: its payee rows are persisted BEFORE
    /// `on_event` books it. `paid` keeps accumulating for the round's
    /// growth block. P6-X19 (X19-R finding 1): `floor` is the round's growth
    /// floor ([`Self::round_floor`]) — a payee that grows the window stores
    /// it before the booking ([`Self::mark_payees`]).
    fn apply_round_event(
        &mut self,
        wallet: &impl WalletWatch,
        ev: SpvEvent,
        paid: &mut Vec<Hash160>,
        floor: Option<u64>,
    ) -> Result<(), CoreError> {
        let before = paid.len();
        self.collect_paid(&ev, paid);
        self.mark_payees(wallet, &paid[before..], floor)?;
        self.on_event(ev)
    }

    /// P6-A2g (Fable 022 item 2): apply one whole scan batch — every
    /// event's ledger effect first, then ONE balance computation and ONE
    /// `BalanceChanged` for the whole batch. One `TxChanged` is kept per
    /// booked tx (PLAN §4.5: never collapsed); they are emitted in
    /// delivery order after the balance, so a subscriber that has seen
    /// any of them can read the matching balances back from the cached
    /// snapshot (the events.rs invariant — each `TxChanged` is preceded
    /// by the `BalanceChanged` describing the state it carries).
    ///
    /// The batch's events are exactly what the side hands `scan_batch`
    /// (ScanTx / ScanWarning / ScanDone; `Progress` ticks are filtered
    /// out in `live.rs`), so no other event kind can interleave: the
    /// `on_event` guard closes an open batch for anything else anyway.
    /// On an error mid-batch the partial batch is flushed best-effort
    /// before the error propagates, so no batch is ever left open and
    /// the next event keeps emitting normally.
    pub(crate) fn apply_scan_batch(&mut self, events: &[SpvEvent]) -> Result<(), CoreError> {
        self.apply_scan_batch_with_marker(events, None)
    }

    /// P6-V41a (finding 057 item 3; finding 056 b): [`Self::apply_scan_batch`]
    /// in ONE database transaction that also writes the batch's resume
    /// marker (`scanned_height = marker`). A crash mid-batch leaves
    /// neither: the next scan resumes at the last committed marker and
    /// re-covers the whole batch (the ledger upserts by txid — no
    /// double-apply). The emissions follow the commit, so no event ever
    /// describes an uncommitted row.
    ///
    /// When an event fails to book, the events before it commit WITHOUT
    /// the marker (each was its own transaction before V41a — the same
    /// stored state) and the error propagates. When the marker cannot share
    /// the transaction (no ledger, or the settings live in another file) it
    /// is written after the commit — still never before the events.
    pub(crate) fn apply_scan_batch_with_marker(
        &mut self,
        events: &[SpvEvent],
        marker: Option<u64>,
    ) -> Result<(), CoreError> {
        self.apply_scan_batch_with(events, marker, None)
    }

    /// [`Self::apply_scan_batch_with_marker`], and P6-X69's re-check cursor
    /// (`cursor`) stored the same way: in the batch's transaction, never
    /// ahead of its rows.
    fn apply_scan_batch_with(
        &mut self,
        events: &[SpvEvent],
        marker: Option<u64>,
        cursor: Option<u64>,
    ) -> Result<(), CoreError> {
        // A nested call is a programming error; flush the outer batch
        // first so this one still ends with its single balance event.
        if self.scan_batch.is_some() {
            self.flush_scan_batch()?;
        }
        self.begin_batch_tx();
        self.scan_batch = Some(Vec::new());
        // P7-S8-7 (item 4): the flag is per batch — this batch's events
        // (a `ScanDone`) set it again if it is the scan's last.
        self.batch_done = false;
        if let Err(e) = self.note_batch_header_times(events) {
            let _ = self.flush_scan_batch();
            return Err(e);
        }
        for ev in events {
            if let Err(e) = self.on_event(ev.clone()) {
                // Best-effort: commit and emit whatever the partial batch
                // applied before the error propagates (a flush failure
                // loses at most events for a batch whose apply already
                // failed).
                let _ = self.flush_scan_batch();
                return Err(e);
            }
        }
        let in_tx = self
            .wallet_db
            .as_deref()
            .is_some_and(|p| self.settings_in_batch_tx(p));
        if let (true, Some(h)) = (in_tx, marker) {
            self.persist_scanned_height(h);
        }
        if in_tx {
            self.persist_recheck_cursor(cursor);
        }
        self.flush_scan_batch()?;
        if let (false, Some(h)) = (in_tx, marker) {
            self.persist_scanned_height(h);
        }
        if !in_tx {
            self.persist_recheck_cursor(cursor);
        }
        Ok(())
    }

    /// P7-S8-7 (item 4): a catching-up scan computes the balances at most
    /// once per this many milliseconds; the skipped one is owed and
    /// settled by [`Self::settle_owed_balances`] before the scan ends.
    const BALANCE_THROTTLE_MS: i64 = 250;

    /// Close an open scan batch (P6-A2g): the deferred emissions land
    /// here — the batch's one `BalanceChanged`, then one `TxChanged` per
    /// booked tx. An empty batch (no `ScanTx` delivered) emits nothing:
    /// the per-event path would not have computed a balance either.
    /// P6-V41a: the batch transaction commits first; a batch that was not
    /// stored emits nothing and fails.
    ///
    /// P7-S8-7 (item 4): the `BalanceChanged` part runs at most once per
    /// 250 ms while the scan is BEHIND — this batch's marker is not at
    /// the top (no `ScanDone`: a batch whose marker sits at the top, or
    /// the scan's last batch, computes unconditionally, so the balances
    /// are always fresh after the last batch). A skipped computation is
    /// owed; every path that ends a scan, a round, a stop, a lock or an
    /// error settles it first ([`Self::settle_owed_balances`]). The batch
    /// still emits its per-tx `TxChanged` summaries — only the balance
    /// read is throttled (P6-M5: the set can change with any booked
    /// coin, so the event may lag by up to one interval, never be lost).
    fn flush_scan_batch(&mut self) -> Result<(), CoreError> {
        self.commit_batch_tx()?;
        let Some(txids) = self.scan_batch.take() else {
            return Ok(());
        };
        if txids.is_empty() {
            return Ok(());
        };
        let Some(l) = &self.ledger else {
            return Ok(());
        };
        // The shared borrow above lasts to the end of the function, so
        // the sibling-field clones happen while it is live (the mutable
        // phase is over — same NLL note as `apply_ledger`).
        let bus = self.bus.clone();
        let plain = self.events.clone();
        let last = std::mem::take(&mut self.batch_done);
        let now = (self.balance_clock)();
        let due = last
            || self
                .last_balance_at
                .is_none_or(|t| now.saturating_sub(t) >= Self::BALANCE_THROTTLE_MS);
        if !due {
            // Still catching up and the last `BalanceChanged` is younger
            // than the interval: skip the read and the event, remember
            // that one is owed.
            self.balance_owed = true;
        } else {
            let b = l.balances().map_err(map_ledger)?;
            self.last_balance_at = Some(now);
            self.balance_owed = false;
            send_ev(bus.as_ref(), &plain, Event::BalanceChanged(map_balances(b)));
        }
        // One `TxChanged` per booked tx, delivery order, read in one batch
        // (P6-V41c, finding 069 item 4: three statements per flush, the
        // address book once). A tx whose apply created no row has an empty
        // slot and emits nothing — `apply_ledger`'s `has_tx_row` gate
        // (P4-A7, B4-R2 N1) without a query per tx.
        let warn = |e: CoreError| {
            send_ev(
                bus.as_ref(),
                &plain,
                Event::Warning(CoreWarning::Message(format!("event summary read: {e}"))),
            )
        };
        match crate::queries::summaries_for(l, &txids) {
            Ok(slots) => {
                for slot in slots.into_iter().flatten() {
                    match slot {
                        Ok(s) => send_ev(bus.as_ref(), &plain, Event::TxChanged(s)),
                        Err(e) => warn(e),
                    }
                }
            }
            Err(e) => warn(e),
        }
        Ok(())
    }

    /// P7-S8-7 (item 4): the owed `BalanceChanged`. Every path that ends
    /// a scan (the last batch computes in its own flush; this covers a
    /// cut one), a round, a batch with the marker at the top, a stop, a
    /// lock or an error settles it first — the stored cached balance the
    /// next start would read is computed from the ledger, never kept
    /// older than the marker it belongs to (the batch that owed it was
    /// already committed: [`Self::flush_scan_batch`] commits before it
    /// decides). No-op when nothing is owed; the owed flag stays set on
    /// a failed computation (the next settlement point retries) but is
    /// cleared when there is no ledger to compute from.
    pub(crate) fn settle_owed_balances(&mut self) -> Result<(), CoreError> {
        if !self.balance_owed {
            return Ok(());
        }
        let Some(l) = self.ledger.as_ref() else {
            self.balance_owed = false;
            return Ok(());
        };
        let b = l.balances().map_err(map_ledger)?;
        self.last_balance_at = Some((self.balance_clock)());
        self.balance_owed = false;
        let bus = self.bus.clone();
        let plain = self.events.clone();
        send_ev(bus.as_ref(), &plain, Event::BalanceChanged(map_balances(b)));
        Ok(())
    }

    /// P3-B4-F1: the tx bytes a replayed `Locked` needs when this process
    /// never saw the tx (`mempool_txs` is empty — an earlier process saved
    /// the row and exited). Reads the `raw` column the ledger stored for
    /// `txid`, decoded exactly as [`crate::queries::summary_for`] does.
    /// `None` when no raw bytes exist (no row, NULL column) or the
    /// read/decode fails: the caller warns and skips the lock — this path
    /// must never surface an error (a red `cmd_sync` retry would spin
    /// forever on a row that cannot be promoted here).
    fn replayed_raw(&self, txid: &Txid) -> Option<RawTx> {
        let conn = self.ledger.as_ref()?.db().conn();
        let raw: Option<Vec<u8>> = conn
            .prepare("SELECT raw FROM transactions WHERE txid = ?1")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![txid.as_bytes()], |r| r.get::<_, Option<Vec<u8>>>(0))
                    .optional()
                    .ok()
            })
            .flatten()
            .flatten();
        crate::queries::decode_raw(&raw, txid).ok().flatten()
    }

    /// True when a `transactions` row exists for `txid`. A bloom false
    /// positive's `Seen` drops the irrelevant tx in `on_seen` (no row), so
    /// [`Self::apply_ledger`] gates its summary read on this (P4-A7, B4-R2 N1):
    /// reading a summary for a row that was never created would only surface a
    /// spurious `event summary read` warning.
    fn has_tx_row(&self, txid: &Txid) -> bool {
        let Some(ledger) = self.ledger.as_ref() else {
            return false;
        };
        let conn = ledger.db().conn();
        conn.prepare_cached("SELECT 1 FROM transactions WHERE txid = ?1")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![txid.as_bytes()], |r| r.get::<_, i64>(0))
                    .optional()
                    .ok()
            })
            .flatten()
            .is_some()
    }

    /// The txids a reorg to `fork_height` will roll back to Pending
    /// (everything mined above the fork point — ledger `on_reorg`).
    /// Enumerated *before* the ledger apply: afterwards those rows have
    /// lost their heights and are indistinguishable from ordinary pending
    /// txs. No wallet → nothing.
    fn rolled_back_txids(&self, fork_height: u64) -> Result<Vec<Txid>, CoreError> {
        let Some(l) = self.ledger.as_ref() else {
            return Ok(Vec::new());
        };
        crate::queries::rolled_back_txids(l, fork_height)
    }

    /// Emit a [`crate::api::TxSummary`] per txid, read *after* the ledger
    /// apply rewrote the rows. `keep` selects which summaries are emitted:
    /// the reorg path keeps every rolled-back row (height cleared, status
    /// Pending → `Unconfirmed`); the Tip path (P5-A3-F1) keeps only rows
    /// whose status actually changed (e.g. Confirmed → Final), so a tip that
    /// flips nothing emits no `TxChanged`. A summary read failure is
    /// surfaced as a `Warning`, never dropped.
    fn emit_rolled(&self, ids: &[Txid], keep: &dyn Fn(&crate::api::TxSummary) -> bool) {
        let Some(l) = self.ledger.as_ref() else {
            return;
        };
        // One batched read for every id (P6-V41c, finding 069 item 4); an
        // id with no row reads as the per-id "vanished" error, as before.
        let slots = match crate::queries::summaries_for(l, ids) {
            Ok(slots) => slots,
            Err(e) => {
                self.emit(Event::Warning(CoreWarning::Message(format!(
                    "event summary read: {e}"
                ))));
                return;
            }
        };
        for (id, slot) in ids.iter().zip(slots) {
            match slot.unwrap_or_else(|| Err(crate::queries::vanished(id))) {
                Ok(s) => {
                    if keep(&s) {
                        self.emit(Event::TxChanged(s));
                    }
                }
                Err(e) => self.emit(Event::Warning(CoreWarning::Message(format!(
                    "event summary read: {e}"
                )))),
            }
        }
    }

    /// P5-FX-020c (Fable 020 item 5): the scan ETA from the batch rate —
    /// the session's scanned span over its elapsed wall time, applied to
    /// the remaining span (`target - scanned`). One finished batch is
    /// not a rate (noise), so the CALLERS gate this on two or more
    /// finished batches and pass `None` before that; the GUI coalescer
    /// (10 Hz) is untouched — it just carries the richer value through.
    fn scan_eta(start: u64, scanned: u64, target: u64, started: Instant) -> u64 {
        let elapsed = started.elapsed().as_secs_f64();
        let done = scanned.saturating_sub(start) as f64;
        if elapsed <= 0.0 || done <= 0.0 {
            return 0;
        }
        let rate = done / elapsed; // heights per second
        let remaining = target.saturating_sub(scanned) as f64;
        (remaining / rate).ceil() as u64
    }

    /// P6-X60: the end of growth pass `pass` (0-based; the startup scan's
    /// or the pump's rescan loop). `last` is the pass's final batch,
    /// `(scanned, eta)`, which the batch loop held back. With a rescan to
    /// follow (`again`) the screens see the next pass start at the range's
    /// floor with the pass slot set, never the range's top; otherwise the
    /// slot clears and the final batch's line goes out. So nothing reads
    /// "scanned to the top" (the import screen's settle, Home's synced)
    /// until the last pass has ended.
    fn emit_pass_end(&self, last: Option<(u64, Option<u64>)>, again: bool, pass: u64, start: u64) {
        if again {
            set_scan_pass(Some(pass + 1));
            self.emit_sync(
                SyncPhase::Scanning,
                start.saturating_sub(1),
                self.tip.height,
                None,
            );
        } else {
            set_scan_pass(None);
            if let Some((scanned, eta)) = last {
                self.emit_sync(SyncPhase::Scanning, scanned, self.tip.height, eta);
            }
        }
    }

    /// P6-X69 ("settled means settled"): what still stands between the
    /// wallet and a settled scan, as the `(height, target)` of a `Scanning`
    /// report; `None` when nothing does. Owed: a growth floor (its re-check
    /// has not finished; the height is the re-check's cursor), a floor or a
    /// marker rewind that waits to be written, a stored marker below
    /// `behind`, and (P6-X123, mainnet) unread blocks of the full-block tail
    /// ([`Self::tail_owed`]; the height stays below the tip for them, so
    /// nothing reads it as done). A paused scan owes nothing here (P5-FX-004a: the pause has
    /// its own fact, and the phase ends steady as before). No wallet, or
    /// no watch: nothing to scan.
    fn scan_owes(&mut self, behind: u64) -> Option<(u64, u64)> {
        let path = self.wallet_db.clone()?;
        if self.watch.is_empty() || rl_spv::scan::scanner::scan_paused() {
            return None;
        }
        let tip = self.tip.height;
        let marker = self
            .read_setting(&path, "scanned_height")
            .and_then(|s| s.parse::<u64>().ok());
        let at = marker.unwrap_or(0).min(tip);
        if self.pending_rewind.is_some() || self.pending_growth_floor.is_some() {
            return Some((at, tip));
        }
        match self.growth_floor() {
            Ok(None) => {}
            Ok(Some(floor)) => {
                let through = self
                    .recheck_cursor()
                    .ok()
                    .flatten()
                    .map_or(floor, |c| c.max(floor));
                return Some((through.min(at), tip));
            }
            Err(_) => return Some((at, tip)),
        }
        match marker {
            Some(m) if m < behind => Some((m, tip)),
            _ if self.tail_owed() => Some((at.min(tip.saturating_sub(1)), tip)),
            _ => None,
        }
    }

    /// P6-X69: say `SteadyState` only when the scan is settled
    /// ([`Self::scan_owes`] with `behind`); otherwise `Scanning` with the
    /// real numbers, and the round that settles it owes the `SteadyState`
    /// (`scan_sync_owed`).
    fn emit_steady(&mut self, behind: u64) {
        let tip = self.tip.height;
        match self.scan_owes(behind) {
            Some((at, target)) => {
                self.scan_sync_owed = true;
                set_scan_state(self.unsettled_state());
                self.emit_sync(SyncPhase::Scanning, at, target, None);
            }
            None => {
                self.scan_sync_owed = false;
                // Review r1 C5: `scan_owes` answers "nothing" for a paused
                // scan, and the startup asks with `behind` 0, so a marker
                // an unserved height still caps passes too. Neither is
                // settled.
                if self.wallet_db.is_some() && !self.watch.is_empty() && !self.note_settled() {
                    set_scan_state(self.unsettled_state());
                }
                self.emit_sync(SyncPhase::SteadyState, tip, tip, None);
            }
        }
    }

    /// P6-X108: the ledger's highest mined row — a coin whose status is
    /// `Confirmed` or `Final` (conflicted and unmined rows never count).
    /// One aggregate value through the ledger's connection, never the
    /// whole ledger.
    fn highest_mined_height(&self) -> Result<Option<u64>, CoreError> {
        let Some(l) = self.ledger.as_ref() else {
            return Ok(None);
        };
        let conn = l.db().conn();
        let h = conn
            .query_row(
                "SELECT MAX(height) FROM utxos WHERE status IN ('Confirmed', 'Final')",
                [],
                |r| r.get::<_, Option<i64>>(0),
            )
            .map_err(|e| {
                CoreError::Io(format!(
                    "spv: reading the ledger's highest mined height failed ({e})"
                ))
            })?;
        Ok(h.filter(|h| *h >= 0).map(|h| h as u64))
    }

    /// P6-X108: does this open find a first scan that never reached the
    /// tip? (a) The ledger's highest mined row is more than
    /// [`FIRST_SCAN_ROW_GAP`] blocks above the stored marker — an
    /// earlier scan booked rows far beyond where the marker sits, so the
    /// marker was set back (an rc.1 restore/import whose scan stopped
    /// mid-range). Or (b) the wallet is a restore/import (its `scan_from`
    /// is exactly 1 — `persist_scan_from` gives every restore 1; a
    /// created wallet's is its checkpoint base, or 0 on regtest — so a
    /// created wallet whose first scan was merely cut keeps today's
    /// CatchUp read) and no scan ever reached this open's tip: the
    /// marker below it. An unreadable ledger fails closed — the write is
    /// cleared again when the scan reaches the tip.
    fn unfinished_first_scan(&self, marker: u64) -> bool {
        match self.highest_mined_height() {
            Ok(Some(h)) => {
                if h > marker.saturating_add(FIRST_SCAN_ROW_GAP) {
                    return true;
                }
            }
            Err(_) => return true,
            Ok(None) => {}
        }
        let scan_from = self
            .wallet_db
            .as_deref()
            .and_then(|path| self.read_setting(path, "scan_from"))
            .and_then(|s| s.parse::<u64>().ok());
        matches!(scan_from, Some(1) if marker < self.tip.height)
    }

    /// P6-X108: write the saved first-scan flag for a scan that never
    /// finished. Runs once per open, before the first scan batch. Only a
    /// MISSING key is written: a present value (`"0"`, `"1"` or anything
    /// else) is the wallet's own state — settled, pending or fail
    /// closed — and is never changed here. A wallet that was simply
    /// closed while catching up (no rows more than [`FIRST_SCAN_ROW_GAP`]
    /// above its marker, not a restore) stays CatchUp: no write.
    /// Best-effort: a failed write leaves the pre-flag behaviour (sends
    /// allowed while the scan runs) and the next open tries again.
    fn backfill_first_scan_flag(&self) {
        let Some(path) = self.wallet_db.as_deref() else {
            return;
        };
        if self
            .read_setting(path, crate::send::FIRST_SCAN_PENDING_KEY)
            .is_some()
        {
            return;
        }
        let Some(marker) = self.stored_marker() else {
            return;
        };
        if !self.unfinished_first_scan(marker) {
            return;
        }
        match self.write_setting(path, crate::send::FIRST_SCAN_PENDING_KEY, "1") {
            Ok(()) => set_first_scan_pending(true),
            Err(e) => eprintln!(
                "spv: writing the first-scan flag failed ({e}) — the wallet \
                 reads pre-flag behaviour until the next open tries again"
            ),
        }
    }

    /// P6-X69f (X69c review C2): the slot's word for a scan that is not
    /// settled, also while it is paused: a growth floor stands or waits to be
    /// written (one that cannot be read counts): the re-check is owed. Else a
    /// first scan below the tip is still the first scan; anything else is
    /// catching up.
    fn unsettled_state(&mut self) -> ScanState {
        if self.pending_growth_floor.is_some() || !matches!(self.growth_floor(), Ok(None)) {
            return ScanState::Recheck;
        }
        let tip = self.tip.height;
        let first = self.wallet_db.as_deref().is_some_and(|path| {
            self.read_setting(path, crate::send::FIRST_SCAN_PENDING_KEY)
                .is_some_and(|v| v != "0")
        });
        // P6-X123: nor is it over while its blocks are still read in full.
        let short = self.stored_marker().is_none_or(|m| m < tip) || self.tail_owed();
        match first && short {
            true => ScanState::Initial,
            false => ScanState::CatchUp,
        }
    }

    /// P6-X77-f1 (X77 Fable review C1, and its second round's C2): the ONE
    /// place the scan reads settled: not paused, nothing owed up to the
    /// tip ([`Self::scan_owes`]) and the stored marker at the tip. The
    /// saved first-scan flag is cleared and the slot says `Settled` (one
    /// log line per change). Returns whether the scan is settled. No event
    /// is sent here.
    ///
    /// Called where a report is due ([`Self::emit_steady`]) and at the end
    /// of every pump round: a round whose scan step brings the marker to
    /// the tip owes no report of its own (the `Tip`, or a startup with a
    /// short marker, said steady already; an appear scan that ended speaks
    /// for itself), so reports alone would leave a restored wallet's sends
    /// refused, and the slot on "catching up", until some later round.
    ///
    /// The flag is written only when it is set: a created wallet (no key)
    /// and a settled one (`"0"`) get no write. A failed clear is not
    /// settled: sends stay refused (fail closed) and the next round tries
    /// again.
    fn note_settled(&mut self) -> bool {
        let Some(path) = self.wallet_db.clone() else {
            return false;
        };
        let tip = self.tip.height;
        // P6-X69f (X77-f1 review F2): no tip is known before the first header
        // pass, and a round with `pump_uncovered` left part of the scan owed.
        if tip == 0
            || self.pump_uncovered
            || self.watch.is_empty()
            || self.attach_failing
            || rl_spv::scan::scanner::scan_paused()
            || self.scan_owes(tip).is_some()
            || self.stored_marker().is_none_or(|m| m < tip)
        {
            return false;
        }
        let key = crate::send::FIRST_SCAN_PENDING_KEY;
        if self.read_setting(&path, key).is_some_and(|v| v != "0")
            && let Err(e) = self.write_setting(&path, key, "0")
        {
            eprintln!(
                "scan: clearing the first-scan flag failed ({e}) — sends stay refused until a \
                 later round clears it"
            );
            return false;
        }
        if spv_scan_state() != Some(ScanState::Settled) {
            eprintln!("scan: settled at {tip}");
        }
        set_scan_state(ScanState::Settled);
        set_first_scan_pending(false);
        true
    }

    fn emit_sync(&self, phase: SyncPhase, height: u64, target: u64, eta_secs: Option<u64>) {
        // P6-X65: while the appeared wallet cannot be attached
        // (`attach_failing`), nothing of it is scanned, so no report reads
        // synced: a `SteadyState` (a `Tip` in a failing round, say) is said
        // as `Scanning` from 0, and every report carries the reason.
        let (phase, height) = if self.attach_failing && phase == SyncPhase::SteadyState {
            (SyncPhase::Scanning, 0)
        } else {
            (phase, height)
        };
        // P6-X123: a scan at the tip reads as done (the first-scan screens
        // settle on it), so no report puts it there while blocks of the
        // full-block tail are unread.
        let height = if phase == SyncPhase::Scanning && height >= target && self.tail_owed() {
            target.saturating_sub(1)
        } else {
            height
        };
        self.emit(Event::Sync(SyncProgress {
            phase,
            height: height as u32,
            target_height: target as u32,
            peers: self.peer_count(),
            eta_secs,
            last_error: self
                .attach_failing
                .then(|| ATTACH_FAILED_WARNING.to_owned()),
            next_retry_secs: None,
            // Fable 016 (D3): rides every transition — the gate sets
            // it before a failed startup, and the cleared value leaves
            // with the next covered scan.
            uncovered_below: self.uncovered_below,
        }));
    }

    fn map_side(e: SpvError) -> CoreError {
        CoreError::Other(e.to_string())
    }
}

/// Emit one event through the attached bus (cache + broadcast) or, for
/// standalone runtimes, through the plain sender. Free function so
/// `apply_ledger` can call it while a `&mut self.ledger` borrow is live.
fn send_ev(bus: Option<&Arc<EventBus>>, plain: &broadcast::Sender<Event>, ev: Event) {
    match bus {
        Some(b) => b.emit(ev),
        None => {
            let _ = plain.send(ev);
        }
    }
}

fn map_ledger(e: impl std::fmt::Display) -> CoreError {
    CoreError::Other(e.to_string())
}

impl std::fmt::Debug for SpvRuntime {
    /// Redacted (AGENTS rule 8): state flags only — no txs, keys, hashes
    /// or watch-set contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpvRuntime")
            .field("chain", &self.chain)
            .field("started", &self.started)
            .field("next_phase", &self.next_phase)
            .field("tip_height", &self.tip.height)
            .field("sml_last", &self.sml_last)
            .field("cl_live", &self.cl_live)
            .field("finality_down", &self.finality_down)
            .field("finality_warned", &self.finality_warned)
            .field("attach_failing", &self.attach_failing)
            .field("watch_len", &self.watch.len())
            .field("own_len", &self.own.len())
            .field("mempool_cached", &self.mempool_txs.len())
            .field("ledger", &self.ledger.is_some())
            .finish()
    }
}

/// A newly added watch-set element (growth reporting for `mark_address_used`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchElement {
    /// A new hash160 (gap window grew, spec 13).
    Hash160(Hash160),
    /// A new unspent outpoint to track.
    OutPoint(OutPoint),
}

/// Elements present in `after` but not in `before`.
fn diff_watch(before: &WatchSet, after: &WatchSet) -> Vec<WatchElement> {
    // P6-V41a (finding 057 item 2): set lookups (was `Vec::contains` per
    // element — quadratic in the window).
    let had_hashes: HashSet<&Hash160> = before.hash160s.iter().collect();
    let had_outpoints: HashSet<&OutPoint> = before.outpoints.iter().collect();
    let mut out = Vec::new();
    for h in &after.hash160s {
        if !had_hashes.contains(h) {
            out.push(WatchElement::Hash160(*h));
        }
    }
    for o in &after.outpoints {
        if !had_outpoints.contains(o) {
            out.push(WatchElement::OutPoint(*o));
        }
    }
    out
}

/// P6-X50 (a4 fix-check, Fable F1): watch GROWTH — `now` holds a hash160
/// or an outpoint that `have` lacks. A membership test, never a length
/// test: the wallet's set also SHRINKS (a spent coin leaves it once its
/// spender is Final), so after a pause the runtime's older set can be the
/// longer one while the wallet's holds new addresses. A set that only lost
/// elements is not growth and starts no rescan.
///
/// P6-X52b (X50 review C2): a yes/no answer, so it stops at the first
/// element `have` lacks and builds no list of them ([`diff_watch`] does
/// that for the callers that hand the new elements on). The membership
/// rule is `diff_watch`'s.
fn watch_gained(have: &WatchSet, now: &WatchSet) -> bool {
    if have == now {
        return false;
    }
    if watch_widened(have, now) {
        return true;
    }
    let had_outpoints: HashSet<&OutPoint> = have.outpoints.iter().collect();
    now.outpoints.iter().any(|o| !had_outpoints.contains(o))
}

/// P6-X69e (X69 review C4): [`watch_gained`]'s first half: the gain holds
/// a new address (the gap window grew), not just the wallet's new coins.
fn watch_widened(have: &WatchSet, now: &WatchSet) -> bool {
    let had_hashes: HashSet<&Hash160> = have.hash160s.iter().collect();
    now.hash160s.iter().any(|h| !had_hashes.contains(h))
}

// ---------------------------------------------------------------------------
// the production wiring (in-slot free functions)

/// Unix seconds since epoch; `0` on the (practically unreachable) pre-epoch
/// path.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Wire the SPV side for the running core (PLAN §5.2; the P3-B4-2 seam).
/// Like [`crate::core::set_broadcaster`], the caller supplies the
/// implementation after `start` — production drives the real `rl-spv`
/// modules, tests install an in-memory fake. The runtime itself is
/// built lazily on the first `spv_*` call (so the wallet db, if any,
/// is already open).
pub fn set_spv_side(side: Arc<dyn SpvSide>) -> Result<(), CoreError> {
    crate::core::with_runtime(|rt| {
        rt.spv_side = Some(side);
        Ok(())
    })
}

/// Fable 013 (P6-W4): how many `SpvRuntime`s this process has built — test
/// support for "one runtime identity while checked out": a confirm during a
/// checked-out runtime must not bump this (a second build would register
/// facts into a throwaway runtime that the next put-back drops; since P6-X56
/// it keeps the wired recording layer instead of adding another).
static SPV_BUILDS: AtomicU64 = AtomicU64::new(0);

/// The `SPV_BUILDS` build count (test support, Fable 013).
pub fn spv_build_count() -> u64 {
    SPV_BUILDS.load(Ordering::SeqCst)
}

/// Fable 013 (P6-W4): whether the stored runtime's own registry tracks
/// `txid` — `false` before any runtime exists or after a Core restart. Test
/// support for "a confirm during a checked-out runtime ends with the tx in
/// the stored runtime's own set". No network I/O; reads the in-memory set.
pub fn spv_own_tracked(txid: Txid) -> bool {
    crate::core::with_runtime(|rt| {
        Ok(rt
            .spv
            .as_ref()
            .map(|s| s.own().is_tracked(txid))
            .unwrap_or(false))
    })
    .unwrap_or(false)
}

/// P6-X56: the broadcaster `Core::confirm` would hand a signed tx to right
/// now (the slot's, after any wrap by `ensure_spv`); `None` when none is
/// wired or no Core runs. Test support for "the production broadcaster stack
/// records and announces a send once"; it sends nothing itself. P6-X83 (X56
/// review C2): hidden from the docs, as it has no production caller.
#[doc(hidden)]
pub fn spv_wired_broadcaster() -> Option<Arc<dyn Broadcaster>> {
    crate::core::with_runtime(|rt| Ok(rt.broadcaster.clone()))
        .ok()
        .flatten()
}

/// Build the runtime inside the slot if `set_spv_side` was called and
/// none exists yet (opens the wallet's ledger when a wallet is open).
///
/// The wired broadcaster is wrapped in [`RecordingBroadcaster`] so an own
/// broadcast made through `Core::confirm` (frozen api.rs) flows into the
/// registry + ledger `OwnBroadcast` fact without a surface change. A
/// broadcaster that is that layer already (what the driver's start wires,
/// [`Broadcaster::records_own_sends`]) is kept as it is (P6-X56). The
/// wrap happens **exactly once** per Core: the build below (and its wrap)
/// runs only while `rt.spv` is `None` AND the runtime is not checked out
/// (`rt.spv_out` false) — `rt.spv` is `None` *only* while a driver has it
/// out of the slot (which sets `spv_out`), so after the first build the
/// runtime is always present and never rebuilt. Fable 013 (P6-W4): a
/// second build while the driver held the real runtime out would register
/// facts into a throwaway runtime that the next put-back drops (before
/// P6-X56 it also added a `RecordingBroadcaster` layer) — so a checked-out
/// runtime is a reason to skip the build, not to start one. Only when an
/// SPV side is actually wired does a core ever build — a B3-2-only core
/// never sees the wrapper and behaves exactly as before.
fn ensure_spv(rt: &mut CoreRuntime) -> Result<(), CoreError> {
    if rt.spv.is_some() {
        return Ok(());
    }
    // Fable 013: the runtime is checked out (a driver holds it out of the
    // slot for a network sequence). Do NOT build a second one here — the
    // caller queues its fact instead; the driver drains it on put-back.
    if rt.spv_out {
        return Ok(());
    }
    let side = rt
        .spv_side
        .clone()
        .ok_or_else(|| CoreError::Other("no spv side wired (call rl_core::set_spv_side)".into()))?;
    let ledger = match rt.db.as_ref() {
        Some(db) => Some(
            open_ledger(db.path(), rt.params)
                .map_err(|e| CoreError::Other(format!("spv runtime ledger open: {e}")))?,
        ),
        None => None,
    };
    // Wrap the broadcaster exactly once so confirm's broadcasts register.
    // P6-X56: `LiveDriver::start_prepared` wires a `RecordingBroadcaster`
    // already; a second layer here lost every send caveat (the inner layer
    // found the outer one's record, took the notes and stayed silent).
    let broadcaster = match rt.broadcaster.take() {
        Some(wired) => {
            let recording: Arc<dyn Broadcaster> = if wired.records_own_sends() {
                wired
            } else {
                Arc::new(RecordingBroadcaster::new(wired))
            };
            rt.broadcaster = Some(recording.clone());
            Some(recording)
        }
        None => None,
    };
    // Attach the shared bus (P3-B4-3): every event from here on also
    // updates the cached snapshot behind `Core::snapshot`.
    rt.spv = Some(
        SpvRuntime::new(
            rt.cfg.network,
            side,
            broadcaster,
            rt.events.sender(),
            Box::new(unix_now),
            ledger,
        )
        .with_bus(rt.events.clone())
        // P5-FX-011: the configured outbound slot count — the `LowPeers`
        // threshold and the `limit` of the published `PeerSummary`.
        .with_peer_limit(rt.cfg.peer_limit)
        // P5-FX-017c-F1: the driver's shared pacing (pacer + clock) —
        // the steady finality retry backs off on the same pacer as the
        // startup loop. Absent (a `Core` without a driver): the legacy
        // every-round retry.
        .with_finality_pacing(crate::driver::pacing())
        // Scan start / resume settings (P3-B4-7): the wallet's settings
        // table plus the stored headers for birthday resolution — the
        // same chain dir `wire_live_side` computes.
        .with_wallet_db(rt.db.as_ref().map(|d| d.path().to_path_buf()))
        .with_chain_dir(rt.cfg.data_dir.join(rt.cfg.network.name()))
        // P4-A1-3: the verified-Electrum fast restore rides the scan
        // phase when the process was started with it enabled.
        .with_electrum(rt.cfg.electrum_enabled.then(|| ElectrumConfig {
            servers: rt.cfg.electrum_servers.clone(),
            socks5: rt.cfg.socks5.clone(),
        }))
        // P6-V31: TLS keys pinned per server in the data dir's pin file.
        .with_electrum_pins(Arc::new(crate::electrum_pins::ElectrumPins::open(
            &rt.cfg.data_dir,
        )))
        // P4-B1-F5 decision 3: the production full-block fetcher, wired by
        // `wire_live_side` next to the SPV side (None when the test seams
        // built the runtime directly).
        .with_hidden_fetcher(hidden_fetcher_slot()),
    );
    // Fable 013 (P6-W4): count the build — a checked-out runtime must never
    // trigger a second one (see [`spv_build_count`]).
    SPV_BUILDS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

// -- P6-V41a: sync driver work counters (finding 057 items 1-3) ------------

/// What the sync driver did, counted per thread (the driver runs on one
/// thread; libtest runs every test on its own, so tests never see each
/// other's counts). The counts are cheap `Cell` adds on paths that already
/// do SQL. The guard test asserts the per-batch work is O(passes), not
/// O(batches).
///
/// - `passes`, `batches`: the scan loops' pass and batch iterations.
/// - `watch_builds`: fresh [`watch_set`] builds (a cache hit is not one).
/// - `db_opens`: wallet connections opened (`WalletDb::open`,
///   `Ledger::open` — each runs the pragmas, the migrations check and a WAL
///   checkpoint).
/// - `stmts_prepared`: statements compiled at this module's call sites — a
///   one-off prepare/execute counts every time, a `prepare_cached`
///   statement once per connection. The statements an open or a `Ledger`
///   method compiles internally are not counted, so the pre-V41a numbers
///   are a lower bound.
/// - `txs_committed`: SQLite transactions committed by the driver — one
///   per autocommit settings write or ledger apply, one per batch
///   transaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SyncCounters {
    pub(crate) passes: u64,
    pub(crate) batches: u64,
    pub(crate) watch_builds: u64,
    pub(crate) db_opens: u64,
    pub(crate) stmts_prepared: u64,
    pub(crate) txs_committed: u64,
}

const NO_SYNC_WORK: SyncCounters = SyncCounters {
    passes: 0,
    batches: 0,
    watch_builds: 0,
    db_opens: 0,
    stmts_prepared: 0,
    txs_committed: 0,
};

thread_local! {
    static SYNC_COUNTERS: std::cell::Cell<SyncCounters> = const { std::cell::Cell::new(NO_SYNC_WORK) };
    /// `(connection address, sql)` pairs already compiled through
    /// [`cached`] on this thread.
    static PREPARED_ON: std::cell::RefCell<HashSet<(usize, &'static str)>> =
        std::cell::RefCell::new(HashSet::new());
}

#[cfg(test)]
/// This thread's counts since the last [`reset_sync_counters`].
pub(crate) fn sync_counters() -> SyncCounters {
    SYNC_COUNTERS.with(|c| c.get())
}

#[cfg(test)]
/// Zero this thread's counts (and forget which statements it compiled).
pub(crate) fn reset_sync_counters() {
    SYNC_COUNTERS.with(|c| c.set(NO_SYNC_WORK));
    PREPARED_ON.with(|p| p.borrow_mut().clear());
}

fn bump(f: impl FnOnce(&mut SyncCounters)) {
    SYNC_COUNTERS.with(|c| {
        let mut v = c.get();
        f(&mut v);
        c.set(v);
    });
}

/// A counted `WalletDb::open` (every open in this module goes through it).
fn open_wallet_db(path: impl AsRef<Path>) -> Result<WalletDb, rl_store::StoreError> {
    bump(|c| c.db_opens += 1);
    WalletDb::open(path)
}

/// A counted `Ledger::open`.
fn open_ledger(
    path: impl AsRef<Path>,
    params: Params,
) -> Result<Ledger, rl_wallet::ledger::LedgerError> {
    bump(|c| c.db_opens += 1);
    Ledger::open(path, params)
}

/// A one-off statement (compiled, run, finalized): counted every time.
fn count_prepare() {
    bump(|c| c.stmts_prepared += 1);
}

/// A statement compiled once per connection (`prepare_cached`): counted
/// the first time this thread asks for it on `conn`.
fn cached<'c>(
    conn: &'c rusqlite::Connection,
    sql: &'static str,
) -> rusqlite::Result<rusqlite::CachedStatement<'c>> {
    let key = (conn as *const rusqlite::Connection as usize, sql);
    if PREPARED_ON.with(|p| p.borrow_mut().insert(key)) {
        count_prepare();
    }
    conn.prepare_cached(sql)
}

/// Forget a closing connection's compiled statements (its statement cache
/// closes with it; a later connection at the same address compiles anew).
fn forget_prepared(conn: &rusqlite::Connection) {
    let at = conn as *const rusqlite::Connection as usize;
    PREPARED_ON.with(|p| p.borrow_mut().retain(|(c, _)| *c != at));
}

/// [`WalletDb::settings_get`]'s statement, cached on `conn` (P6-V41a).
fn settings_get_on(conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<String>> {
    cached(conn, "SELECT value FROM settings WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()
}

/// [`WalletDb::settings_set`]'s statement, cached on `conn` (P6-V41a).
fn settings_set_on(conn: &rusqlite::Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    cached(
        conn,
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                 value      = excluded.value,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')",
    )?
    .execute(params![key, value])
    .map(|_| ())
}

/// P6-V41a (finding 057 item 1): everything [`watch_set`] reads, reduced to
/// values that move whenever its result can:
/// - `rev`: [`CoreRuntime::watch_changed`] — a new or dropped xpub, the
///   imported keys, the wallet db (unlock, lock, create/restore);
/// - `db`: which wallet file the rows come from;
/// - `derived`: the shared index's extent — the derived part lists every
///   hash as far as extended, so a grown gap window (a payment marked used)
///   or any other extension grows a length, and another xpub changes the
///   first hash;
/// - `imported_keys`: the unlocked imported keys;
/// - `imported_rows`: the imported `addresses` rows (an import);
/// - `imported_pubkeys`: how many of those rows carry a pubkey (P6-X157:
///   the first unlock after the v12 upgrade fills them, and the set must
///   then gain the pubkey elements even where nothing else moved);
/// - `utxo_changes`: the ledger's UTXO change counter (P7-S8-7 item 2) —
///   moved ONLY when the watch set's membership can change: a coin row
///   added or removed, a spending tx going `Final`, a reorg rolling mined
///   txs back. A scan batch that books a payment but adds no coin, no
///   address and no spender leaves it alone, so the cached set survives
///   it. (The general ledger change counter — P6-A2f's `CHANGE_COUNTER_KEY`
///   — bumps on every applied event and on every batch's recorded header
///   times, so keyed on it the cache would miss on exactly those batches;
///   it still serves rl-core's `history` caches.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchKey {
    rev: u64,
    db: Option<PathBuf>,
    derived: Option<(usize, usize, Option<Hash160>)>,
    imported_keys: usize,
    imported_rows: i64,
    imported_pubkeys: i64,
    utxo_changes: Option<String>,
}

/// P6-V41a: the last watch set built and the key it was built under (kept
/// on the [`CoreRuntime`], next to what it is built from).
#[derive(Debug, Clone)]
pub(crate) struct WatchCache {
    key: WatchKey,
    set: WatchSet,
}

/// The UTXO change counter, the imported row count and how many of those
/// rows carry a pubkey (P6-X157) in one cached read.
const WATCH_KEY_SQL: &str = "SELECT (SELECT value FROM settings WHERE key = ?1), \
     (SELECT COUNT(*) FROM addresses WHERE account = ?2), \
     (SELECT COUNT(pubkey) FROM addresses WHERE account = ?2)";

/// The imported keys' rows (P4-B5-F1) with their pubkeys (P6-X157, schema
/// v12; NULL until the row's first write by a v12 build).
const IMPORTED_ROWS_SQL: &str = "SELECT address, pubkey FROM addresses WHERE account = ?1";

/// P6-X168 fallback (a keyed-address set bigger than [`KEYED_IN_CAP`]):
/// the watched coins (the same two sets [`Ledger::watched_outpoints_on`]
/// reads, so the same v10/v11 indexes serve them) with their `address`
/// column, so the build can mark the outpoints whose payee's pubkey is
/// already in the filters (P2PKH coins — a spend pushes that pubkey, so
/// the filter catches it without the outpoint element). One pass per set;
/// the row's `address` is matched as a base58 string against the build's
/// keyed addresses. Fetches a row per coin — used only when the IN-list
/// statement cannot carry the key set.
const WATCHED_COIN_ADDR_SQL: &str =
    "SELECT txid, vout, address FROM utxos WHERE spent_by_txid IS NULL";
const WATCHED_SPENT_COIN_ADDR_SQL: &str = "SELECT u.txid, u.vout, u.address FROM transactions t CROSS JOIN utxos u ON u.spent_by_txid = t.txid AND u.spent_by_txid IS NOT NULL WHERE t.status != 'Final'";

/// [`watch_set`]'s keyed-classification IN list stops at this many
/// addresses (one statement carries the whole list inlined; ~36 bytes
/// each keeps the SQL under SQLite's length limit with room to spare).
/// Above it, the per-coin address read above is used instead.
const KEYED_IN_CAP: usize = 25_000;

/// [`watch_set`]'s keyed classification: the outpoints of the coins paid to
/// an address in `keyed_addrs` (the base58 display of a P2PKH address whose
/// pubkey this build pushes — its spend pushes that pubkey in its scriptSig
/// and Core's matcher tests every scriptSig push, so a peer delivers the
/// spend without the outpoint element; P6-X168). The coins are the SAME two
/// sets [`Ledger::watched_outpoints_on`] reads (the unspent, plus the spent
/// ones whose spending tx is not `Final` yet — P6-M5), so the result is
/// always a subset of the match set.
///
/// At most `cap` addresses classify in ONE statement (the scan probes the
/// IN list per row; base58 cannot inject a quote — its alphabet is
/// [1-9A-HJ-NP-Za-km-z]). Above it, the coins' addresses are read (rows
/// fetched per coin) and classified in Rust: a 130k-coin build would pay
/// ~120 ms for that read on top of this build, so the cap keeps the common
/// case on the scan.
fn classify_keyed(
    db: &WalletDb,
    keyed_addrs: &HashSet<String>,
    cap: usize,
    keyed: &mut HashSet<OutPoint>,
) -> Result<(), SpvError> {
    if keyed_addrs.len() <= cap {
        bump(|c| c.stmts_prepared += 1);
        let sql = format!(
            "SELECT txid, vout FROM utxos WHERE (spent_by_txid IS NULL \
             OR spent_by_txid IN (SELECT txid FROM transactions \
             WHERE status != 'Final')) AND address IN ({})",
            keyed_addrs
                .iter()
                .map(|a| format!("'{a}'"))
                .collect::<Vec<_>>()
                .join(",")
        );
        // P6-X168-R C4: `prepare`, not `prepare_cached`: the IN-list text
        // differs on every build, so a cached copy would never be hit and
        // each build would leave a dead statement in the cache.
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(|e| SpvError::Watch(e.to_string()))?;
        let rows = stmt
            .query_map(
                [],
                // The 32-byte array copies the blob onto the stack
                // (no per-row heap allocation; a 130k-coin build
                // materialises every row here) and fails on any
                // other length.
                |r| Ok((r.get::<_, [u8; 32]>(0)?, r.get::<_, i64>(1)?)),
            )
            .map_err(|e| SpvError::Watch(e.to_string()))?;
        for row in rows {
            let (bytes, vout) = row.map_err(|e| SpvError::Watch(e.to_string()))?;
            keyed.insert(OutPoint {
                txid: Hash256::from_stored(bytes),
                vout: vout as u32,
            });
        }
    } else {
        // A key set too big for one IN list: read the coins' addresses
        // (rows fetched per coin) and classify in Rust.
        bump(|c| c.stmts_prepared += 2);
        for sql in [WATCHED_COIN_ADDR_SQL, WATCHED_SPENT_COIN_ADDR_SQL] {
            let mut stmt = cached(db.conn(), sql).map_err(|e| SpvError::Watch(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| SpvError::Watch(e.to_string()))?;
            for row in rows {
                let (txid, vout, addr) = row.map_err(|e| SpvError::Watch(e.to_string()))?;
                let bytes: [u8; 32] = txid
                    .as_slice()
                    .try_into()
                    .map_err(|_| SpvError::Watch("utxos.txid is not 32 bytes".to_string()))?;
                let op = OutPoint {
                    txid: Hash256::from_stored(bytes),
                    vout: vout as u32,
                };
                if keyed_addrs.contains(&addr) {
                    keyed.insert(op);
                }
            }
        }
    }
    Ok(())
}

/// Read [`WatchKey`] off the runtime: one cached statement on its open
/// wallet connection, no build.
fn watch_key(rt: &CoreRuntime) -> Result<WatchKey, SpvError> {
    let derived = match &rt.watch_only {
        Some(wo) => {
            // The same extension `watch_set` does first (a no-op when the
            // index already covers the windows), so the extent read here
            // is the one a build would list.
            for internal in [false, true] {
                wo.extend_window(internal, rt.gap.window(internal).end)
                    .map_err(|e| SpvError::Watch(e.to_string()))?;
            }
            Some(wo.index_extent())
        }
        None => None,
    };
    let (utxo_changes, imported_rows, imported_pubkeys) = match rt.db.as_ref() {
        Some(db) => cached(db.conn(), WATCH_KEY_SQL)
            .and_then(|mut stmt| {
                stmt.query_row(
                    params![
                        rl_wallet::ledger::UTXO_CHANGE_COUNTER_KEY,
                        IMPORTED_ACCOUNT as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
            })
            .map_err(|e| SpvError::Watch(e.to_string()))?,
        None => (None, 0, 0),
    };
    Ok(WatchKey {
        rev: rt.watch_rev,
        db: rt.db.as_ref().map(|d| d.path().to_path_buf()),
        derived,
        imported_keys: rt.imported.as_ref().map_or(0, |acc| acc.len()),
        imported_rows,
        imported_pubkeys,
        utxo_changes,
    })
}

/// P6-V41a (finding 057 item 1): the watch set the sync driver asks for at
/// every batch boundary — the cached set while its [`WatchKey`] is
/// unchanged, a fresh [`watch_set`] build (and a new cache entry) when any
/// key part moved. The key is read BEFORE the build, so a change that lands
/// between the two only makes the next call rebuild once more.
pub(crate) fn cached_watch_set(rt: &mut CoreRuntime) -> Result<WatchSet, SpvError> {
    let key = watch_key(rt)?;
    if let Some(hit) = rt.watch_cache.as_ref().filter(|c| c.key == key) {
        return Ok(hit.set.clone());
    }
    let set = watch_set(rt)?;
    rt.watch_cache = Some(WatchCache {
        key,
        set: set.clone(),
    });
    Ok(set)
}

/// The production wallet-watch source: gap window (both chains) over the
/// xpub's derived addresses, the imported keys' `addresses` rows (P4-B5-F1
/// — written at restore and re-written by every unlock, so the set is the
/// same locked or unlocked), plus every ledger outpoint not yet spent by a
/// `Final` tx (PLAN §5.8; P6-M5, see the loop). While the vault is unlocked, `rt.imported` adds the same
/// imported hash160s too — de-dup is by hash160.
///
/// P6-F016: the derived part extends the shared derived-address index to
/// the current windows and reads the per-chain vectors — no per-address
/// derivation, no base58 round-trips, O(1) de-dup (the pre-P6-F016 path
/// derived every address from scratch and de-duplicated with
/// `Vec::contains`).
///
/// P6-V41a: this is the FRESH build (counted as `watch_builds`); the sync
/// driver asks [`cached_watch_set`], which rebuilds only when a key part
/// moved.
pub(crate) fn watch_set(rt: &CoreRuntime) -> Result<WatchSet, SpvError> {
    use rl_primitives::address::Address;
    use rl_primitives::hash::hash160;
    use rl_spv::bloom::policy::is_pubkey_len;

    bump(|c| c.watch_builds += 1);
    let mut ws = WatchSet::default();
    let mut seen: HashSet<Hash160> = HashSet::new();
    let mut seen_pk: HashSet<Vec<u8>> = HashSet::new();
    // P6-X157: one pusher for both forms. `pk` is the serialized key that
    // hashes to `h` (the caller checks it), or `None` (a P2SH address, or
    // an imported row written before v12 and not yet re-written by an
    // unlock): then only the hash160 is watched, as before.
    let mut push = |h: Hash160, pk: Option<&[u8]>| {
        if seen.insert(h) {
            ws.hash160s.push(h);
        }
        if let Some(pk) = pk
            && seen_pk.insert(pk.to_vec())
        {
            ws.pubkeys.push(pk.to_vec());
        }
    };

    if let Some(wo) = &rt.watch_only {
        // Both chains to their current gap windows (no-ops when the
        // shared index already covers them), then read the vectors in
        // the old order: external ascending, then internal ascending.
        for internal in [false, true] {
            let win = rt.gap.window(internal);
            wo.extend_window(internal, win.end)
                .map_err(|e| SpvError::Watch(e.to_string()))?;
        }
        // P6-X157: the pubkeys come from the same index entries (one
        // derivation, kept beside the hash): entry `i` hashes to entry `i`.
        for internal in [false, true] {
            let hashes = wo.window_hashes(internal);
            let pks = wo.window_pubkeys(internal);
            for (i, h) in hashes.into_iter().enumerate() {
                push(h, pks.get(i).map(|pk| &pk[..]));
            }
        }
    }

    // P6-X157: while unlocked, each imported key gives its hash160 and its
    // serialized pubkey (33 or 65 bytes by its WIF flag) from one
    // `public_key_bytes` call — the address it was before is that hash's
    // P2PKH, so the hash160 set is unchanged.
    if let Some(acc) = &rt.imported {
        for k in acc.keys() {
            let pk = k.public_key_bytes();
            push(Hash160::from_stored(hash160(&pk)), Some(&pk));
        }
    }

    if let Some(db) = rt.db.as_ref() {
        // P4-B5-F1 decision 3: the imported keys' rows — `watch_set` reads
        // them whether the vault is locked or not (the in-memory
        // `rt.imported` above exists only while unlocked), so a locked
        // wallet watches the same imported hash160s. P6-X157: and the same
        // pubkeys, from the row's `pubkey` column (v12, written by
        // `persist_imported_addresses`). A NULL column gives no pubkey
        // element; a column that is not a key of the row's address (bad
        // disk data) is ignored rather than watched.
        let mut stmt =
            cached(db.conn(), IMPORTED_ROWS_SQL).map_err(|e| SpvError::Watch(e.to_string()))?;
        let rows = stmt
            .query_map([IMPORTED_ACCOUNT as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
            })
            .map_err(|e| SpvError::Watch(e.to_string()))?;
        for row in rows {
            let (s, pk) = row.map_err(|e| SpvError::Watch(e.to_string()))?;
            match Address::parse(&s, &rt.params) {
                Ok(Address::P2pkh(h)) => {
                    let pk = pk.filter(|pk| {
                        is_pubkey_len(pk.len()) && Hash160::from_stored(hash160(pk)) == h
                    });
                    push(h, pk.as_deref());
                }
                Ok(Address::P2sh(h)) => push(h, None),
                // Bech32 is dormant on RTM (No-SegWit, ADR-0004): nothing to
                // watch there.
                Ok(Address::Bech32 { .. }) => {}
                Err(e) => return Err(SpvError::Watch(e.to_string())),
            }
        }
        // P6-V41a (finding 057 item 3): the ledger rows through the
        // runtime's open connection — no second `Ledger` (a fresh
        // connection, the migrations check, a WAL checkpoint) per build.
        // Two statements (P6-X152: the two partial indexes serve the two
        // sets; the coins' rows are not read — that property stays).
        bump(|c| c.stmts_prepared += 2);
        // P6-M5 (the owner's 11-21 Windows test): a spent coin stays
        // watched until the tx that spends it is Final. A send with
        // no change pays none of our addresses, so its input's
        // outpoint is the only element a peer's filter can match it
        // by. Our own broadcast marks the coin spent at once (Fable
        // F7); dropping the outpoint then meant the send's block was
        // never delivered and the send stayed Pending for good. Kept
        // until Final, a reorg that un-mines the send is seen too.
        let coins =
            Ledger::watched_outpoints_on(db.conn()).map_err(|e| SpvError::Watch(e.to_string()))?;
        ws.outpoints.extend(coins);
        //
        // P6-X168: the outpoints the filters may leave out (`keyed`) are
        // the coins paid to a P2PKH address whose pubkey this same build
        // pushes into the filters — a spend of such a coin pushes that
        // pubkey in its scriptSig and Core's matcher tests every scriptSig
        // push, so a peer delivers the spend without the outpoint element.
        // That is what keeps a 128k-coin restore under the BIP37 filter
        // cap (the owner's big-wallet run, 12-02). A coin on a P2SH
        // address, or on an imported row whose pubkey is NULL, keeps its
        // outpoint. The address set is built once from this build's
        // pubkeys (base58 display; no per-coin decode), and the coins
        // are classified against it in one statement — the read above
        // stays index-only (P6-X152).
        let keyed_addrs: HashSet<String> = ws
            .pubkeys
            .iter()
            .map(|pk| Address::p2pkh(Hash160::from_stored(hash160(pk))).display(&rt.params))
            .collect();
        if !keyed_addrs.is_empty() {
            classify_keyed(db, &keyed_addrs, KEYED_IN_CAP, &mut ws.keyed)?;
        }
    }
    Ok(ws)
}

/// The outcome of [`spv_startup_with_stop`] (P5-A0-3).
#[derive(Debug)]
pub enum SpvStartupResult {
    /// The sequence reached steady state (the event stream decides the
    /// rest).
    Steady,
    /// The stop flag tripped mid-sequence — header sync saw it between
    /// rounds, or the scan at a batch boundary. A clean exit: the caller
    /// returns, it does NOT retry.
    Cancelled,
    /// A phase failed and the stop flag never tripped: the caller may
    /// retry after its delay.
    Failed(CoreError),
}

// P5-A0-F2: the Core generation the current DRIVER thread recorded at
// thread start — `None` on every other thread (CLI, tests, the GUI's
// command thread), where the stale check is skipped.
thread_local! {
    static THREAD_GEN: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Record the current Core generation as this thread's (the driver's
/// `spv-startup` / `spv-pump` threads and the consolidation runner's
/// thread call it as their first act).
pub(crate) fn set_thread_generation() {
    THREAD_GEN.with(|g| g.set(Some(crate::core::generation())));
}

/// Whether this thread belongs to a driver whose Core has since been
/// replaced (a restart landed while it was running). Non-driver threads
/// are never stale.
pub(crate) fn stale_driver_thread() -> bool {
    THREAD_GEN.with(|g| {
        g.get()
            .is_some_and(|recorded| recorded != crate::core::generation())
    })
}

// The driver's scan-pause token (P5-FX-004a), bridged into the rl-spv
// slots: `LiveDriver` publishes it at start (start_prepared) and clears
// it in teardown; `spv_startup_with_stop` and `spv_pump` read it around
// each scan window and publish it to the rl-spv side, which is where
// every scan path (the scanner's batch boundaries, the SpvRuntime batch
// loops) actually reads it. Process-wide: one Core per process, one
// driver per Core, so the slot always holds the current driver's token.
static SCAN_PAUSE: Mutex<Option<Arc<AtomicBool>>> = const { Mutex::new(None) };

/// P6-X69: the driver's stop flag, for the steady rounds. The startup
/// sequence gets it as an argument; a pump round had none, so a scan that
/// ran inside a round (an import made while the app runs, a growth
/// re-check) never saw the app closing: "shutdown exceeded 5 s".
static SCAN_STOP: Mutex<Option<Arc<AtomicBool>>> = const { Mutex::new(None) };

/// Publish (or clear, with `None`) the driver's stop flag for
/// [`spv_pump`]'s rounds.
pub(crate) fn set_scan_stop_token(flag: Option<Arc<AtomicBool>>) {
    *SCAN_STOP.lock().unwrap_or_else(|e| e.into_inner()) = flag;
}

/// The tokens of one steady round, published to the rl-spv side (the
/// scanner builds its per-session control from them): cleared when the
/// guard drops, on every exit path.
pub(crate) struct RoundTokens;

impl Drop for RoundTokens {
    fn drop(&mut self) {
        rl_spv::scan::scanner::set_scan_pause(None);
        // Review r1 C11: a round detached after the 5 s bound may end
        // after a driver restart; the flag in the slot is then the new
        // startup's, and clearing it would hide a quit from that scan.
        if !stale_driver_thread() {
            rl_spv::scan::scanner::set_stop_flag(None);
        }
    }
}

/// Publish the driver's scan-pause token (P5-FX-004a) and, P6-X69, its
/// stop flag for the round that holds the returned guard.
pub(crate) fn publish_round_tokens() -> RoundTokens {
    if let Some(pause) = scan_pause_token() {
        rl_spv::scan::scanner::set_scan_pause(Some(pause));
    }
    let stop = SCAN_STOP.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(stop) = stop {
        rl_spv::scan::scanner::set_stop_flag(Some(stop));
    }
    RoundTokens
}

/// P6-X69: the startup sequence has finished (the runtime is back in its
/// slot and steady). The pump thread's start condition beside the cached
/// `SteadyState`: a start that ends with a re-check still owed reports
/// `Scanning`, and the rounds are what finish that re-check.
///
/// P6-X123: or with full blocks still unread. The CLI's sync loop runs its
/// rounds on the same condition.
pub fn spv_startup_done() -> bool {
    crate::core::with_runtime(|rt| Ok(rt.spv.as_ref().is_some_and(|s| s.started))).unwrap_or(false)
}

/// Publish (or clear, with `None`) the driver's scan-pause token — see
/// the slot note above.
pub(crate) fn set_scan_pause_token(flag: Option<Arc<AtomicBool>>) {
    *SCAN_PAUSE.lock().unwrap_or_else(|e| e.into_inner()) = flag;
}

/// The driver's current scan-pause token (None when no driver is live).
fn scan_pause_token() -> Option<Arc<AtomicBool>> {
    SCAN_PAUSE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// P6-G07: clear the process-wide SPV slots for the next test (called from
/// `crate::core::test_guard`).
#[cfg(test)]
pub(crate) fn test_reset() {
    if let Some(slot) = SYNC_STEP.get() {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    if let Some(slot) = HIDDEN_FETCHER.get() {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    *SCAN_PAUSE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *SCAN_STOP.lock().unwrap_or_else(|e| e.into_inner()) = None;
    scan_state_slot(|s| s.store(0, Ordering::Release));
}

/// Run the PLAN §5.2 startup sequence (headers → SML → sporks →
/// ChainLock → scan → mempool → steady) against the running core.
///
/// [`spv_startup_with_stop`] with a flag that never trips: no stop
/// request is possible, so the side's cancel checks (header sync
/// between rounds, the scan at each batch boundary) never fire.
///
/// (The runtime-slot notes of [`spv_startup_with_stop`] apply.)
pub fn spv_startup() -> Result<(), CoreError> {
    let never = Arc::new(AtomicBool::new(false));
    match spv_startup_with_stop(&never) {
        SpvStartupResult::Steady => Ok(()),
        // Unreachable with a flag that never trips — mapped anyway, so
        // the mapping stays total.
        SpvStartupResult::Cancelled => Err(CoreError::Other("spv startup cancelled".into())),
        SpvStartupResult::Failed(e) => Err(e),
    }
}

/// Run the PLAN §5.2 startup sequence with the caller's stop flag
/// (P5-A0-3 — the GUI can cancel a restore and close within 5 s):
/// before the sequence runs, the flag is published to the `rl-spv` side
/// on this thread (cleared on every exit path). Header sync checks it
/// between rounds; the scanner at each batch boundary and returns a
/// typed `Cancelled`. Nothing is half-written: the scan mark advances
/// only on finished batches, so a cancelled restore resumes from its
/// last batch on the next start.
///
/// A tripped flag maps a failed sequence to
/// [`SpvStartupResult::Cancelled`] — a clean exit, not a retry (the
/// flag is the single source of truth: an error with the flag set means
/// a stop was requested, whatever the phase reported).
///
/// The runtime is **taken out of the slot** for the duration of the
/// sequence: [`RuntimeWatch::watch`] re-enters `crate::core::with_runtime`
/// (it reads the gap policy and ledger from the slot), and the process-wide
/// slot lock is not reentrant — holding it through `startup` would deadlock
/// on the first `watch()`. It is put back on every exit path, success or
/// failure. Call it from outside any tokio runtime: the production side
/// (`rl-spv`'s `LiveNet`) blocks a runtime of its own (P3-B4-9: the CLI
/// runs it on a plain `std::thread`).
pub fn spv_startup_with_stop(stop: &Arc<AtomicBool>) -> SpvStartupResult {
    // P5-A0-F2: this thread's driver was restarted away while it sat in
    // its retry backoff — the slot holds another Core's runtime; exit
    // cleanly (the stop-request shape) instead of starting a second
    // startup for the new Core.
    if stale_driver_thread() {
        return SpvStartupResult::Cancelled;
    }
    // Publish the flag to the side; the guard clears it on every exit
    // path, including the early ones below.
    rl_spv::scan::scanner::set_stop_flag(Some(Arc::clone(stop)));
    // P5-FX-004a: publish the driver's scan-pause token too, so the
    // startup scan's batch boundaries honour a cancel pressed while the
    // sequence runs (it clears on every exit path with the guard).
    if let Some(pause) = scan_pause_token() {
        rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    }
    struct StopFlagGuard;
    impl Drop for StopFlagGuard {
        fn drop(&mut self) {
            rl_spv::scan::scanner::set_stop_flag(None);
            // P5-FX-004a: clear the pause token with the shutdown flag —
            // no scan window of this sequence is open anymore.
            rl_spv::scan::scanner::set_scan_pause(None);
        }
    }
    let _guard = StopFlagGuard;
    let spv = match check_out_spv() {
        Ok(spv) => spv,
        Err(e) => return SpvStartupResult::Failed(e),
    };
    // No slot lock held here: `RuntimeWatch` re-locks it per `watch()`
    // call, and `Core::snapshot` (the CLI poll) may interleave freely
    // while the sequence runs.
    let (spv, res) = run_checked_out(spv, |spv| spv.startup(&RuntimeWatch));
    // P5-A0-F2 + P5-X1 (P5-A0-F2-R note b): the scan can outlive the
    // driver's join deadline — a restart may have swapped the slot to the
    // NEXT Core while we were away. The stale check and the slot write
    // run under ONE lock acquisition (`core::store_spv`; the entry check
    // above covers the backoff case, this covers the mid-sequence case),
    // so a restart — generation bump and runtime swap under that same
    // lock — is atomic with respect to the check: a stale thread can
    // never write the old runtime into the next Core's slot. On `Stale`
    // `spv` is dropped there (its `Drop` stops the side) and we exit
    // cleanly instead.
    match crate::core::store_spv(spv) {
        Ok(crate::core::SpvStoreOutcome::Stale) => {
            eprintln!(
                "spv: startup finished on a stale thread — discarding the result (the Core restarted mid-sequence)"
            );
            SpvStartupResult::Cancelled
        }
        Ok(crate::core::SpvStoreOutcome::Stored) => {
            // Fable 013 (P6-W4): the runtime is back in the slot — replay the
            // facts that queued while it was checked out.
            drain_pending_facts();
            match res {
                Ok(()) => SpvStartupResult::Steady,
                Err(_) if stop.load(Ordering::SeqCst) => SpvStartupResult::Cancelled,
                Err(e) => SpvStartupResult::Failed(e),
            }
        }
        Err(e) => SpvStartupResult::Failed(e),
    }
}

/// P4F-5 decision 1: asset ids that reached a `Verified` row through
/// the sync-side resolver during this process's life — the sync
/// summary's `resolved N asset(s)` line. `0` before a runtime exists or
/// with Electrum off.
pub fn spv_assets_resolved() -> Result<u32, CoreError> {
    crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        Ok(rt
            .spv
            .as_ref()
            .ok_or_else(|| CoreError::Other("spv runtime missing".to_string()))?
            .assets_resolved)
    })
}

/// P4F-5 decision 2: resolve ONE asset id now (the `asset resolve`
/// command; the GUI's "Verify this asset" sheet, P5-FX-024b). Runs the
/// ladder's Electrum rung once against the configured servers — held
/// headers and the chain's checkpoint anchor when the chain store
/// exists, the height derived from the tx itself — and caches the
/// result in the wallet database. No vault needed; a failure is an
/// error the caller shows, never a crash.
///
/// P5-FX-024b (Fable 024 item 2, PLAN §6.8): this is the one resolve the
/// USER asked for, so the Electrum fast path being OFF (the default) no
/// longer refuses it — the explicit request is the consent for the
/// contact; nothing resolves assets automatically. Only a MISSING server
/// list refuses, as the typed [`CoreError::NoElectrumServers]`. A
/// `Verified` cached row answers without touching the network at all.
///
/// A chain store that does not exist yet (an unsynced wallet) cannot
/// prove, so the ladder falls through to a `raw` row: the id is cached
/// without metadata, and a later `sync --electrum` (with the store in
/// place) verifies it for real.
pub fn spv_resolve_asset(asset_id: &str) -> Result<crate::asset_meta::CachedMeta, CoreError> {
    let (servers, socks5, db_path, chain_dir, chain, data_dir) = crate::core::with_runtime(|rt| {
        if rt.cfg.electrum_servers.is_empty() {
            return Err(CoreError::NoElectrumServers);
        }
        let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
        Ok((
            rt.cfg.electrum_servers.clone(),
            rt.cfg.socks5.clone(),
            db.path().to_path_buf(),
            rt.cfg.data_dir.join(rt.cfg.network.name()),
            rt.cfg.network,
            rt.cfg.data_dir.clone(),
        ))
    })?;
    // P6-V31: the same pin file the runtime's connections use.
    let pins = crate::electrum_pins::ElectrumPins::open(&data_dir);
    let db = match open_wallet_db(&db_path) {
        Ok(d) => d,
        Err(e) => return Err(CoreError::Io(format!("wallet db open: {e}"))),
    };
    // P5-FX-024b: a `Verified` cached row answers before ANY network work
    // (a repeat "Verify" press opens no socket) — the ladder's rung 1
    // does the same check, but the per-server connect below would
    // happen first.
    if let Ok(Some(row)) = crate::asset_meta::cache_get(db.conn(), asset_id)
        && row.source == crate::asset_meta::MetaSource::Verified
    {
        return Ok(row);
    }
    // The checkpoint anchor is a pure function of the chain (the store
    // is not needed); held headers exist only when the store does —
    // without them rung 2 cannot prove and the ladder falls through to
    // a `raw` row.
    let Some(anchor) = SpvRuntime::electrum_anchor(chain) else {
        return Err(CoreError::Other(
            "no checkpoint anchor for this chain".to_string(),
        ));
    };
    let held = match rl_spv::live::shared_store::SharedStore::for_dir(&chain_dir).take_store() {
        Ok(store) => Some(StoreHeldHeaders {
            store: std::sync::Mutex::new(store),
        }),
        Err(_) => None,
    };
    let held_dyn: Option<&dyn rl_electrum::HeldHeaders> =
        held.as_ref().map(|h| h as &dyn rl_electrum::HeldHeaders);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CoreError::Other(format!("runtime build: {e}")))?;
    let outcome = runtime.block_on(async {
        let mut last_err = String::from("no electrum server was reachable");
        for server in &servers {
            let endpoint = match SpvRuntime::electrum_endpoint(server, socks5.as_deref()) {
                Some(e) => e,
                None => {
                    last_err = format!("bad electrum server {server:?}");
                    continue;
                }
            };
            let mut client = match ElectrumClient::connect_pinned(&endpoint, &pins).await {
                Ok(c) => c.with_read_timeout(Duration::from_secs(30)),
                Err(e) => {
                    // P6-V31: a refused key reads as its plain sentence.
                    last_err = match rl_electrum::CertRefused::from_error(&e) {
                        Some(r) => crate::electrum_pins::refusal_sentence(r),
                        None => format!("{server}: {e}"),
                    };
                    continue;
                }
            };
            let res = crate::asset_meta::resolve(
                db.conn(),
                Some(&mut client),
                held_dyn,
                &anchor,
                None,
                None,
                asset_id,
            )
            .await;
            match res {
                Ok(r) => return Ok(r.meta),
                Err(e) => last_err = e.to_string(),
            }
            break; // first reachable server wins (fast-restore policy)
        }
        Err(last_err)
    });
    match outcome {
        Ok(meta) => Ok(meta),
        Err(msg) => Err(CoreError::Other(msg)),
    }
}

/// P6-X83 (X56 review): run a startup sequence or a pump round on the
/// runtime checked out of the slot. A round that panics puts the runtime
/// back first (through the same staleness-checked [`crate::core::store_spv`])
/// and then goes on unwinding, so the slot is never left empty with
/// `spv_out` set (which made every later round and own-send record fail with
/// "spv runtime missing"). The panic path does not replay the queued facts;
/// the next put-back does. On a normal return the caller puts it back.
/// Fix round 1 (review C1): a scan batch the panic left open is rolled back
/// and closed first ([`SpvRuntime::abandon_scan_batch`]).
fn run_checked_out<T>(spv: SpvRuntime, f: impl FnOnce(&mut SpvRuntime) -> T) -> (SpvRuntime, T) {
    run_checked_out_with(spv, f, |spv| {
        if let Ok(crate::core::SpvStoreOutcome::Stored) = crate::core::store_spv(spv) {
            eprintln!("spv: a round panicked — the runtime went back to the slot");
        }
    })
}

/// [`run_checked_out`] with the panic path's put-back passed in (a unit
/// test holds the runtime instead of the process-wide slot).
fn run_checked_out_with<T>(
    mut spv: SpvRuntime,
    f: impl FnOnce(&mut SpvRuntime) -> T,
    put_back: impl FnOnce(SpvRuntime),
) -> (SpvRuntime, T) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut spv))) {
        Ok(v) => (spv, v),
        Err(payload) => {
            spv.abandon_scan_batch();
            put_back(spv);
            std::panic::resume_unwind(payload)
        }
    }
}

/// Take the runtime out of the slot for a startup sequence or a pump round
/// (building it first if needed). Fable 013 (P6-W4): `spv_out` marks it
/// checked out — `ensure_spv` must not build a second one while it is out,
/// and `store_spv` clears the mark on the put-back. P6-X83: the mark is set
/// only once the take succeeded.
fn check_out_spv() -> Result<SpvRuntime, CoreError> {
    crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        let spv = rt
            .spv
            .take()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        rt.spv_out = true;
        Ok(spv)
    })
}

/// One steady-state pump (phase 7).
pub fn spv_pump() -> Result<(), CoreError> {
    // P5-A0-F2: a pump round running on a thread whose driver was
    // restarted away must not take the NEXT Core's runtime (an
    // incomplete `ensure_spv` would race the new startup thread) — skip
    // the round; the stale thread exits at its next stop check.
    if stale_driver_thread() {
        return Ok(());
    }
    // P5-FX-004a: publish the driver's scan-pause token for this round —
    // the round's scan paths (the side's step-2 batches and the
    // appeared-wallet rescan) read it at every batch boundary. Cleared on
    // every exit path by the guard (the next round republishes).
    // P6-X69: and the driver's stop flag, so a scan inside the round ends
    // at its next batch boundary when the app closes.
    let _guard = publish_round_tokens();
    // P4F-13 (Fable F017): a round can grow the wallet's gap window, so
    // the wallet comes in like `startup` does — the spv is taken out of
    // the slot (RuntimeWatch re-locks it per call), pumped, then put
    // back.
    let spv = check_out_spv()?;
    let (spv, res) = run_checked_out(spv, |spv| spv.pump(&RuntimeWatch));
    // Fable 013 (P6-W4): put it back through the SAME staleness-checked store
    // as startup (P5-X1): a mid-round restart swaps the slot to the NEXT
    // Core, and a stale pump must not store its runtime into that slot (the
    // entry check above covers the backoff case, this covers mid-round). On a
    // normal round `stale_driver_thread` is false → `Stored`; then drain the
    // facts that queued while the runtime was out.
    match crate::core::store_spv(spv) {
        Ok(crate::core::SpvStoreOutcome::Stale) => {
            eprintln!(
                "spv: pump finished on a stale thread — discarding the round (the Core restarted mid-round)"
            );
        }
        Ok(crate::core::SpvStoreOutcome::Stored) => {
            drain_pending_facts();
        }
        Err(e) => return Err(e),
    }
    res
}

/// P6-X26: settle the own sends whose undo queued while the runtime was
/// checked out (or whose undo write failed) on the stored runtime. A settle
/// that fails again stays queued for the next put-back. No runtime (stopped
/// SPV): the queue waits, and the rebroadcast it would gate cannot run.
fn settle_pending_undone(rt: &mut CoreRuntime) {
    let Some(spv) = rt.spv.as_mut() else { return };
    // P6-X45b: a wallet whose ledger this runtime has not attached yet: the
    // runtime cannot undo or read the row, so the queue waits for the attach
    // (settling now would only forget the id and leave the row behind).
    if spv.ledger.is_none() && rt.db.is_some() {
        return;
    }
    for id in std::mem::take(&mut rt.pending_undone) {
        if let Err(e) = spv.settle_undone(id) {
            eprintln!("spv: an own send's undo failed again (retried at the next put-back): {e}");
            rt.pending_undone.push(id);
        }
    }
}

/// Fable 013 (P6-W4): replay the facts that queued while the SPV runtime was
/// checked out (a driver held it out of the slot). Runs on the driver thread
/// immediately after the runtime is stored back — the slot lock is never held
/// across network I/O:
///
/// - `pending_undone` (P6-X26): settled first, under the same lock as the
///   pops below, so the round's rebroadcast never sees an undone send: a
///   gone row leaves the `OwnTxs` registry, a failed write is tried again
///   (still failing: queued for the next put-back).
/// - `pending_own`: replayed through [`spv_announce_own`] (each re-acquires
///   the slot itself; no network I/O, so running them back-to-back is safe).
///   The durable `OwnBroadcast` row was already written (before the
///   broadcast, P6-X01); the replay joins the in-memory `OwnTxs` registry
///   and emits the events. It writes no ledger row, so a send that was
///   undone meanwhile is not brought back.
/// - `pending_used`: the gap growth + watch refresh are applied DIRECTLY on
///   the stored runtime under the slot (no re-entry through `RuntimeWatch`,
///   which would deadlock the non-reentrant slot), then `extend_watch` runs
///   OUTSIDE the slot lock (network). FIFO: each queue drains in order.
fn drain_pending_facts() {
    // Settle the queued undos, then pop both queues, under one lock (no I/O).
    let (owns, useds) = match crate::core::with_runtime(|rt| {
        settle_pending_undone(rt);
        // P6-X80: a "Send again" answered while the runtime was out.
        if let Some(before) = rt.held_released.take()
            && let Some(spv) = rt.spv.as_mut()
        {
            spv.release_held_sends(before);
        }
        Ok((
            rt.pending_own.drain(..).collect::<Vec<_>>(),
            rt.pending_used.drain(..).collect::<Vec<_>>(),
        ))
    }) {
        Ok(v) => v,
        // No core in the slot (shut down) — nothing to drain.
        Err(_) => return,
    };
    // Own broadcasts: no network I/O — replay through the public seam.
    for tx in &owns {
        spv_announce_own(tx);
    }
    if useds.is_empty() {
        return;
    }
    // Used addresses: gap mark + watch refresh under the slot; capture the
    // side Arc and the grown set so the network call happens without the lock.
    let (side, grown, need_extend) = match crate::core::with_runtime(|rt| {
        // Gap growth first (its mutable borrow ends before the next step).
        for (internal, index) in &useds {
            rt.gap.mark_used(*internal, *index);
        }
        // The grown watch set (P6-V41a: through the runtime's cache — the
        // gap marks above moved its key, so this rebuilds).
        let after = cached_watch_set(rt).map_err(|e| CoreError::Other(e.to_string()))?;
        // Now touch the stored runtime: record the delta, update its watch,
        // and capture the side Arc + set for the network call outside the lock.
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        let before = spv.watch.clone();
        let added = diff_watch(&before, &after);
        spv.set_watch(after.clone());
        let side = spv.side.clone();
        Ok((side, after, !added.is_empty()))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("spv: drain of queued used-address marks failed: {e}");
            return;
        }
    };
    if need_extend && let Err(e) = side.extend_watch(&grown) {
        eprintln!("spv: drain extend_watch failed: {e}");
    }
}

/// P5-FX-011 (Fable 011): the steady round's peer-facts step — publish
/// the side's handshaken peer count and distinct /16 subnets as
/// `PeersChanged` when they change (the `LowPeers` dip latch lives in
/// the same call). Best-effort at the call site: a warning, never
/// fatal — the next round retries.
///
/// P6-W7 (P5-FX-RB-R N2): the stale-driver guard the other steady-round
/// publishers have (`spv_pump`, `spv_rebroadcast_if_due`): a pre-restart
/// driver thread must not publish its round's peer facts into the NEXT
/// core (it would build a runtime for that core from its side and emit
/// a stale `PeersChanged` — plus the `LowPeers` dip — onto the new
/// core's bus, where the next real round would inherit both). A stale
/// thread skips quietly; the next FRESH round publishes for its own
/// core.
pub fn spv_publish_peers() -> Result<(), CoreError> {
    if stale_driver_thread() {
        return Ok(());
    }
    crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        spv.publish_peers();
        Ok(())
    })
}

/// P5-FX-011 (the owner's D8): the steady round's rebroadcast step — every
/// own tx still unmined is re-sent on a TIMER: the first steady round
/// after start always runs it (a fresh process reloaded the set from
/// the ledger at startup, so nothing is lost across restarts), then it
/// runs every [`REBROADCAST_SECS`] (10 minutes) while the set stays
/// non-empty. It replaces the "on new peer" seam (removed by P6-W13):
/// a peer arriving mid-cycle no longer matters — the timer does.
///
/// Runs on the driver thread inside its own round: the rebroadcast set,
/// broadcaster and event sink are cloned OUT of the slot first — the
/// broadcaster call may await, so the slot guard must not outlive the
/// synchronous part (a second runtime is never built, the driver's
/// `small_runtime` block_on is the one used).
/// `now` is the driver's clock (the test seam that jumps it past the
/// period without real waiting). Returns how many txs were re-sent
/// this round (0 when not due, nothing is unmined, or no broadcaster is
/// wired — the last case leaves the timer unset so the next round
/// retries once one appears).
///
/// P6-AS4-f1 (Fable C1): a create (type 8) a peer REFUSED in the round is
/// not re-sent again in this session: each re-send of a taken name costs a
/// peer for a day (DoS 100), and only a new draft can fix a refusal. It
/// stays in the registry, so its block is still found and the 48 h drop
/// still frees its coins. A normal send retries. A refusal never undoes the
/// record (the send's first broadcast alone decides record or undo, P6-X26).
/// A round in which a peer answered arms the timer even when every re-send
/// was refused, so that retries on the 10-minute cadence, not every steady
/// round; a round that reached no peer is retried the next round, as before.
pub fn spv_rebroadcast_if_due(now: Instant) -> Result<u32, CoreError> {
    if stale_driver_thread() {
        return Ok(0);
    }
    let (txs, b, bus, plain) = crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        // P6-X26: a send whose first broadcast has not returned (that attempt
        // alone decides record or undo, a4G F3), or whose undo is queued.
        let skip: Vec<Txid> = rt
            .own_in_flight
            .iter()
            .chain(&rt.pending_undone)
            .copied()
            .collect();
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        let due = spv.own.any_unmined()
            && spv.last_rebroadcast.is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(REBROADCAST_SECS)
            });
        let mut txs = Vec::new();
        if due {
            // P6-X80: an old backup's unconfirmed sends wait for the user's
            // answer (read only when a re-send is due).
            let hold = read_sends_hold(rt.db.as_ref());
            for (id, tx) in spv.own.unmined() {
                let held = match hold {
                    SendsHold::None => false,
                    SendsHold::Before { at, .. } => spv.own.first_seen(id).is_none_or(|t| t <= at),
                    SendsHold::All => true,
                };
                if spv.own_row_settled(&id) {
                    // P6-X26 belt: an undone send (no row) is never re-sent;
                    // P6-X79: nor is one that lost a double spend.
                    spv.own.drop(id);
                    spv.hidden_start.remove(&id);
                } else if !skip.contains(&id) && !held {
                    txs.push((id, tx));
                }
            }
        }
        Ok((
            txs,
            spv.broadcaster.clone(),
            spv.bus.clone(),
            spv.events.clone(),
        ))
    })?;
    // P6-AS4-f1 (Fable C1): the creates (type 8) a peer refused this round
    // (never re-sent), and whether any peer answered at all.
    let mut refused_creates: Vec<Txid> = Vec::new();
    let mut answered = false;
    let n = if txs.is_empty() {
        0
    } else {
        match &b {
            Some(b) => {
                let rt = crate::driver::small_runtime()?;
                let mut n = 0u32;
                rt.block_on(async {
                    for (id, tx) in &txs {
                        match b.broadcast(tx).await {
                            Ok(_) => n += 1,
                            Err(e) => {
                                if matches!(&e, CoreError::BroadcastRejected { .. }) {
                                    answered = true;
                                    if tx.tx_type
                                        == u16::from(rl_primitives::tx::TxType::NewAsset.to_u8())
                                    {
                                        refused_creates.push(*id);
                                    }
                                }
                                let ev = Event::Warning(CoreWarning::Message(format!(
                                    "rebroadcast {id}: {e}"
                                )));
                                match &bus {
                                    Some(bus) => bus.emit(ev),
                                    None => {
                                        let _ = plain.send(ev);
                                    }
                                }
                            }
                        }
                    }
                });
                n
            }
            // No broadcaster wired (a sideless shape): nothing can be
            // sent — leave `last_rebroadcast` unset so the next round
            // retries instead of arming the 10-minute clock.
            None => 0,
        }
    };
    // A round can take a minute: a Core that was stopped meanwhile has nothing
    // to record here, and another one's timer is not ours.
    if (n > 0 || answered) && !stale_driver_thread() {
        crate::core::with_runtime(|rt| {
            if let Some(spv) = rt.spv.as_mut() {
                for id in refused_creates {
                    spv.own.refused(id);
                }
                spv.last_rebroadcast = Some(now);
            }
            Ok(())
        })?;
    }
    Ok(n)
}

/// The 48 h drop sweep; returns the txids dropped.
pub fn spv_tick() -> Result<Vec<Txid>, CoreError> {
    crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        spv.tick()
    })
}

/// P4-B1-F7 decision 2: the steady-round tip-time retry — note the current
/// tip's verified time in the ledger if it isn't recorded yet ([`SpvRuntime::note_tip_time`]).
/// The sync loop runs it once per steady round: a `Tip` whose stored
/// header lagged the event (a silent no-op at event time) is caught here
/// on the next round. Best-effort at the call site: a warning, never fatal.
pub fn spv_note_tip_time() -> Result<(), CoreError> {
    crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        spv.note_tip_time()
    })
}

/// The heights a `ledger.header_times` settings value covers (comma-joined
/// "height:time" pairs, ascending — the ledger's bounded storage row):
/// unparseable pieces count as covering none, so a changed format degrades
/// to "record again" (idempotent), never to "skip a needed record".
fn row_heights(value: &str) -> Vec<u64> {
    value
        .split(',')
        .filter_map(|pair| {
            pair.split_once(':')
                .and_then(|(h, _)| h.parse::<u64>().ok())
        })
        .collect()
}

/// P4-B1-F8 decision 3: fetch `heights` through the fetcher's
/// [`HiddenBlockFetcher::fetch_many`] — P6-F014b: the whole plan in ONE
/// call (the fetcher spreads the 16-block chunks across the wired peers
/// concurrently, one kept-open connection per peer; the default trait
/// implementation degrades to one-by-one fetches). Every height still
/// goes through [`SpvRuntime::apply_hidden_catchup`] — the
/// `verify_full_block` proof against the STORED header's root: a failed
/// batch entry is dropped here and its height stays unfetched for the
/// next pass. Result order matches the plan's.
pub async fn fetch_hidden_blocks(
    fetcher: &dyn HiddenBlockFetcher,
    heights: &[(u64, Hash256)],
) -> Vec<(u64, Hash256, Option<Block>)> {
    let mut fetched = Vec::with_capacity(heights.len());
    if heights.is_empty() {
        return fetched;
    }
    // P6-F014b: the whole plan in ONE fetch (see `run_hidden_catchup`).
    let hashes: Vec<Hash256> = heights.iter().map(|(_, h)| *h).collect();
    let results = fetcher.fetch_many(&hashes, None).await;
    for ((height, hash), result) in heights.iter().zip(results) {
        match result {
            Ok(block) => fetched.push((*height, *hash, Some(block))),
            Err(e) => {
                // endpoint + height only (rule 8): the height stays
                // unfetched, the next pass retries it elsewhere.
                eprintln!("hidden-catchup: {e} (height {height})");
            }
        }
    }
    fetched
}

/// P4-B1-F5 decision 3: the hidden-tx confirmation pass — an async step
/// beside [`spv_publish_peers`], run by the sync loop after `pump` and
/// before `tick` (decision 4).
///
/// Plans the unfetched heights ([`SpvRuntime::plan_hidden_catchup`] — the
/// waiting txs' ranges plus, since P4-B1-F6, the full-block catch-up
/// tail of the scan range), then runs [`run_hidden_slices`]: fetch one slice
/// of the plan in ONE call (P6-F014b — `fetch_full_blocks` spreads the
/// 16-block chunks across the wired peers concurrently, one
/// kept-open connection per peer; the default trait implementation
/// degrades to one-by-one fetches), prove every block against the
/// STORED header's root (`verify_full_block`, F4), book the result
/// ([`SpvRuntime::catch_up_hidden_batch`]) and go on to the next slice
/// (P6-X123) — a pass cut short keeps what
/// it proved, and an own tx is booked the moment its block lands (P4-B1-F10
/// decision 2). A failed check or a silent peer leaves that height
/// unfetched — the next pass retries it on another endpoint; the pass
/// never aborts sync. `deadline` (P4-B1-F10 decision 3) bounds the whole
/// sync, including the catch-up: once it passes the pass stops fetching
/// (what booked stays booked) and lets the sync exit as before. `None`
/// (no `--timeout`, also `restore --fast`) fetches the whole plan exactly
/// as before. P6-X123: a slice that leaves a growth floor ends the pass (the
/// tail above it waits for the re-check; the next round plans again), and a
/// closing app ends it between slices and inside a fetch. Returns how many
/// txids were confirmed on this pass.
pub async fn spv_catch_up_hidden(deadline: Option<Instant>) -> Result<usize, CoreError> {
    let (plan, fetcher) = crate::core::with_runtime(|rt| {
        ensure_spv(rt)?;
        let spv = rt
            .spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
        Ok((spv.plan_hidden_catchup()?, spv.hidden_fetcher.clone()))
    })?;
    let Some(fetcher) = fetcher else {
        return Ok(0);
    };
    // An empty plan fetched nothing: the stored tail is already current.
    if plan.heights.is_empty() {
        return Ok(0);
    }
    // P6-F014b (finding 014 item 5): while the full-block pass runs, the
    // scan line names what is happening ("reading 2,638 blocks for futures
    // and assets") instead of a finished-looking `scanning N/N eta 0s`.
    // The step lives in a process slot the CLI and GUI read; the nudge
    // re-emits the progress so both refresh it mid-pass.
    let named = plan.heights.len() > HIDDEN_QUIET_PLAN;
    let pass = run_hidden_slices(
        &*fetcher,
        &plan,
        deadline,
        |left| {
            if named {
                set_sync_step(Some(hidden_step_line(left)));
                nudge_sync_progress();
            }
        },
        |fetched| {
            crate::core::with_runtime(|rt| {
                catch_up_held(rt, |spv, held| spv.catch_up_hidden_slice(held, fetched))
            })
        },
    );
    let confirmed = or_stopped(pass, rl_spv::scan::scanner::stop_requested)
        .await
        .unwrap_or(Ok(0));
    // P6-X60: cleared on the error path too — the first-scan screens hold
    // their settle while a step shows, so a leaked label would hold them.
    if named {
        set_sync_step(None);
        nudge_sync_progress();
    }
    let confirmed = confirmed?;
    crate::core::with_runtime(|rt| {
        if let Some(spv) = rt.spv.as_mut() {
            spv.end_hidden_pass();
        }
        Ok(())
    })?;
    Ok(confirmed)
}

/// P6-X123: the step line of the full-block pass, `left` blocks before its
/// end.
fn hidden_step_line(left: usize) -> String {
    let blocks = if left == 1 { "block" } else { "blocks" };
    format!(
        "reading {} {blocks} for futures and assets",
        group_digits(left as u64)
    )
}

/// `work`, or `None` when the app is closing before it ends (a full-block
/// fetch can take minutes on slow peers; what is dropped is asked again).
async fn or_stopped<T>(work: impl Future<Output = T>, closing: impl Fn() -> bool) -> Option<T> {
    let mut work = std::pin::pin!(work);
    loop {
        match tokio::time::timeout(HIDDEN_STOP_POLL, work.as_mut()).await {
            Ok(done) => return Some(done),
            Err(_) if closing() => return None,
            Err(_) => {}
        }
    }
}

/// P6-X123: the plan, one slice after the other ([`run_hidden_catchup`] each:
/// fetch, prove, book): the first takes [`HiddenCatchupPlan::first`] heights,
/// every other `HIDDEN_SLICE`. `show` is told before each slice how many
/// blocks are left. `apply` books a slice and returns how many txids it
/// confirmed and whether a growth floor stands now. The pass ends early on
/// such a floor, on a slice that brought no block at all, past the `deadline`
/// and while the app closes; the next round plans what is left.
pub async fn run_hidden_slices(
    fetcher: &dyn HiddenBlockFetcher,
    plan: &HiddenCatchupPlan,
    deadline: Option<Instant>,
    mut show: impl FnMut(usize),
    mut apply: impl FnMut(&[(u64, Hash256, Option<Block>)]) -> Result<(usize, bool), CoreError>,
) -> Result<usize, CoreError> {
    let mut left = plan.heights.as_slice();
    let mut take = plan.first.max(1);
    let mut confirmed = 0usize;
    while !left.is_empty() && !rl_spv::scan::scanner::stop_requested() {
        let (slice, rest) = left.split_at(take.min(left.len()));
        show(left.len());
        let mut go_on = false;
        confirmed += run_hidden_catchup(fetcher, slice, deadline, |fetched| {
            let (booked, floor) = apply(fetched)?;
            go_on = !floor;
            Ok(booked)
        })
        .await?;
        if !go_on {
            break;
        }
        left = rest;
        take = HIDDEN_SLICE;
    }
    Ok(confirmed)
}

/// P4-B1-F10 decisions 2+3: the catch-up pass body over one fetcher —
/// testable without the process slot. Fetches ALL `heights` in one call
/// (P6-F014b: the 16-block chunks spread across the wired
/// peers concurrently, one kept-open connection per peer — the default
/// trait implementation degrades to one-by-one), booking the result as
/// soon as it verifies: `apply` (production wires
/// [`SpvRuntime::catch_up_hidden_batch`] through the slot) runs on the
/// fetched batch — so a pass cut short by the `deadline` keeps what it
/// proved, and an own tx is booked the moment its block lands.
/// Once the `deadline` passes
/// the pass stops fetching and returns what the partial fetch confirmed;
/// `None` fetches the whole plan as before. A failed check or a silent
/// peer leaves that height unfetched for the next pass (rule 8: only the
/// endpoint and height log).
pub async fn run_hidden_catchup(
    fetcher: &dyn HiddenBlockFetcher,
    heights: &[(u64, Hash256)],
    deadline: Option<Instant>,
    mut apply: impl FnMut(&[(u64, Hash256, Option<Block>)]) -> Result<usize, CoreError>,
) -> Result<usize, CoreError> {
    if heights.is_empty() {
        return Ok(0);
    }
    // Decision 3: the sync's deadline bounds the WHOLE sync, including
    // the catch-up — stop before any fetch once it has already passed
    // (what booked stays booked); the sync exits on its own check as
    // before. P6-F014b: the deadline is ALSO enforced inside the fetch
    // (`fetch_many`'s `deadline` param) — a pass cut short mid-batch
    // returns what arrived, which books below, and the rest replans on
    // the next pass.
    if let Some(d) = deadline
        && Instant::now() >= d
    {
        return Ok(0);
    }
    // P6-F014b: ONE fetch call — the 16-block chunks spread
    // across the wired peers concurrently (one kept-open connection per
    // peer), replacing the one-handshake-per-batch serial loop.
    let hashes: Vec<Hash256> = heights.iter().map(|(_, h)| *h).collect();
    let results = fetcher.fetch_many(&hashes, deadline).await;
    let mut fetched = Vec::with_capacity(heights.len());
    for ((height, hash), result) in heights.iter().zip(results) {
        match result {
            Ok(block) => fetched.push((*height, *hash, Some(block))),
            Err(e) => {
                // endpoint + height only (rule 8): the height stays
                // unfetched, the next pass retries it elsewhere.
                eprintln!("hidden-catchup: {e} (height {height})");
            }
        }
    }
    if !fetched.is_empty() {
        // Decision 2: book what verifies — never held back for the end
        // of the pass (there is no longer one: the whole plan is a
        // single fetch, and a deadline-cut fetch books its partial
        // result right here).
        return apply(&fetched);
    }
    Ok(0)
}

/// Mark an address used: extend the gap window and hand the grown watch
/// set to the SPV side (spec 13 + A4 `filteradd`). Returns what was added.
///
/// Fable 013 (P6-W4): while the runtime is checked out (a driver holds it
/// out of the slot), the mark is QUEUED (`pending_used`) and returned as an
/// empty vec — the gap growth, watch refresh and `extend_watch` are applied
/// by the driver's drain when the runtime is stored back (in queue order).
///
/// P6-G09 (finding 058): the runtime lock is taken ONCE. The gap mark and
/// the grown watch set are computed here, on the runtime this closure
/// holds, and `apply_grown_watch` finishes the job — the old code called
/// `SpvRuntime::mark_address_used(&RuntimeWatch, ..)` inside, and
/// `RuntimeWatch::mark_used`/`watch` re-entered `with_runtime` on the same
/// thread: a deadlock on the non-reentrant slot that froze the GUI. No
/// `RuntimeWatch` call runs inside `with_runtime` any more.
pub fn spv_mark_address_used(internal: bool, index: u32) -> Result<Vec<WatchElement>, CoreError> {
    crate::core::with_runtime(|rt| {
        if rt.spv_out {
            rt.pending_used.push((internal, index));
            return Ok(Vec::new());
        }
        ensure_spv(rt)?;
        rt.gap.mark_used(internal, index);
        // Same error shape `RuntimeWatch::watch` gives (its `map_side`
        // mapping), so callers see the old error unchanged.
        let after = watch_set(rt).map_err(SpvRuntime::map_side)?;
        rt.spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?
            .apply_grown_watch(after)
    })
}

/// Record an own broadcast (called by B3-2's `confirm` once a signed tx
/// is handed to the broadcaster): ledger `OwnBroadcast` + rebroadcast
/// registry (P5-FX-011: the steady round's timer re-sends it until it is
/// mined). Errors are a soft fail (the send itself already succeeded);
/// callers log the warning.
///
/// Offline commands (`send` wires a broadcaster but no SPV side) still
/// write the `OwnBroadcast` row straight to the wallet db (P3-B4-9 item 4):
/// the in-memory `OwnTxs` registry dies with the process, and the ledger
/// row is what the next `sync`'s startup reload re-registers.
pub fn spv_register_own(tx: &RawTx) {
    if let Err(e) = crate::core::with_runtime(|rt| {
        // P6-V24b: a broadcast begun under an earlier Core (on a thread that
        // recorded its generation: the driver's, the consolidation runner's)
        // that returns after a restart writes nothing into the next Core's
        // wallet. Checked under the slot lock, like `store_spv`, so a
        // restart cannot slip in between.
        if stale_driver_thread() {
            return Ok(());
        }
        if rt.spv_side.is_some() {
            // Fable 013 (P6-W4): the runtime is checked out (a driver holds it
            // out of the slot for a network sequence). Do NOT build a second
            // one here — queue the in-memory registration for the driver's
            // drain on put-back. The durable `OwnBroadcast` ledger fact is
            // written NOW (it needs only the db + params, not the runtime) so
            // a Core that stops before the drain still repairs on restart;
            // re-applying it at drain is idempotent (`on_own_broadcast` upserts).
            if rt.spv_out {
                rt.pending_own.push(tx.clone());
                if let Some(db) = rt.db.as_ref() {
                    let mut ledger = open_ledger(db.path(), rt.params)
                        .map_err(|e| CoreError::Other(format!("own broadcast ledger open: {e}")))?;
                    ledger
                        .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
                        .map_err(map_ledger)?;
                }
                return Ok(());
            }
            ensure_spv(rt)?;
            let spv = rt
                .spv
                .as_mut()
                .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
            return spv.register_own(tx);
        }
        // No SPV wiring: no registry to join; persist the fact only.
        let Some(db) = rt.db.as_ref() else {
            return Ok(()); // no wallet: nothing to record
        };
        let mut ledger = open_ledger(db.path(), rt.params)
            .map_err(|e| CoreError::Other(format!("own broadcast ledger open: {e}")))?;
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
            .map_err(map_ledger)
    }) {
        // No slot / no core — nothing to record; the tx is still broadcast.
        eprintln!("spv_register_own: {e}");
    }
}

/// What [`spv_record_own`] did with a send about to be broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnRecord {
    /// This call wrote the record: the caller announces it after the
    /// broadcast, or undoes it when the network provably did not take it.
    New,
    /// The wallet already knew the tx (a rebroadcast, a repeat): nothing to
    /// announce and nothing to undo, whatever the broadcast returns.
    Known,
    /// No Core or no wallet in the slot: nothing to record.
    NoWallet,
}

/// The durable half of an own record on a db the caller names, without the
/// SPV runtime (checked out, or never wired): `true` when the row is new.
fn record_own_on_db(db_path: &Path, params: Params, tx: &RawTx) -> Result<bool, CoreError> {
    let mut ledger = open_ledger(db_path, params)
        .map_err(|e| CoreError::Other(format!("own broadcast ledger open: {e}")))?;
    let known = ledger.status_of(&tx.txid()).map_err(map_ledger)?.is_some();
    ledger
        .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
        .map_err(map_ledger)?;
    Ok(!known)
}

/// P6-X01 (closing-review finding 103, the owner, 11-24 "Fix in v1"): record
/// an own send BEFORE its first byte goes to a peer. The ledger row, its
/// change coin and the hold on its inputs are on disk when this returns, so
/// a kill, a crash or a closed app during the broadcast (up to 30 s) leaves
/// a wallet that still lists the payment and does not offer its coins to
/// the next send. The restart's reload re-registers the row for rebroadcast
/// and the 48 h rule, like every own tx.
///
/// Fails closed: an error means nothing was recorded and the caller must
/// NOT broadcast. No event is emitted here (see [`spv_announce_own`]).
pub(crate) fn spv_record_own(tx: &RawTx) -> Result<OwnRecord, CoreError> {
    let id = tx.txid();
    let recorded = crate::core::with_runtime(|rt| {
        // P6-V24b: a send begun by a thread of an earlier Core (the driver's,
        // the consolidation runner's) must not write into the next Core's
        // wallet — and so, since the record comes first, must not go out.
        if stale_driver_thread() {
            return Err(CoreError::Other(
                "the wallet was restarted; nothing was sent".into(),
            ));
        }
        // P6-X26: this attempt's record replaces an undo of the same txid
        // still queued for the put-back, which must not delete the new row.
        //
        // P6-X53 (review C2): the queued undo is dropped only AFTER this
        // record succeeded (a failed record leaves it for the put-back), and
        // the attempt is then `New` even when the old row was still there
        // (the undo's write had failed): it owns the undo again, so a second
        // refusal removes the row instead of leaving it, held, for 48 h.
        let was_undone = rt.pending_undone.contains(&id);
        if rt.spv_side.is_some() && !rt.spv_out {
            ensure_spv(rt)?;
            // P6-X45b (X45 review C1, money): the runtime records the send
            // only when it has the wallet's ledger, or when there is no
            // wallet at all. A wallet in the slot whose ledger the runtime
            // has not attached (a restore or a backup made while the app
            // runs, until the next round's attach; for as long as that
            // attach keeps failing) made `record_own` see "no wallet": it
            // wrote no row and no hold on the inputs, said "new", and the
            // payment went out. Such a send takes the db branch below.
            let wallet_present = rt.db.is_some();
            let spv = rt
                .spv
                .as_mut()
                .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
            if spv.ledger.is_some() || !wallet_present {
                let new = spv.record_own(tx)?;
                rt.pending_undone.retain(|q| *q != id);
                return Ok(mark_in_flight(rt, id, new || was_undone));
            }
        }
        // The runtime is checked out (Fable 013, P6-W4: a driver holds it
        // for a network sequence), no SPV side is wired (offline `send`),
        // or (P6-X45b) the runtime has not attached this wallet's ledger:
        // the durable fact needs only the db + params. The rebroadcast
        // registry learns the tx from `spv_announce_own` after the
        // broadcast, as for every record made here.
        let Some(db) = rt.db.as_ref() else {
            return Ok(OwnRecord::NoWallet);
        };
        let queued = rt.pending_own.iter().any(|q| q.txid() == id);
        let new = record_own_on_db(db.path(), rt.params, tx)? && !queued;
        rt.pending_undone.retain(|q| *q != id);
        Ok(mark_in_flight(rt, id, new || was_undone))
    });
    match recorded {
        // No Core in the slot: no wallet to protect (as before P6-X01).
        Err(CoreError::NotStarted) => Ok(OwnRecord::NoWallet),
        other => other,
    }
}

/// P6-X26 (a4G F3): a NEW record is in flight until its first broadcast
/// returns (the [`InFlight`] guard clears it); the steady rebroadcast skips it
/// meanwhile, so only that attempt decides whether the record stands.
fn mark_in_flight(rt: &mut CoreRuntime, id: Txid, new: bool) -> OwnRecord {
    if !new {
        return OwnRecord::Known;
    }
    if !rt.own_in_flight.contains(&id) {
        rt.own_in_flight.push(id);
    }
    OwnRecord::New
}

/// P6-X01: the broadcast of a send [`spv_record_own`] recorded returned
/// `Ok` (accepted or unconfirmed): join the rebroadcast registry if needed
/// and emit its `BalanceChanged` + `TxChanged`. With the runtime checked
/// out the tx is queued for the driver's drain, which calls this again.
/// Soft-fails: the record is already on disk and the tx is out.
pub(crate) fn spv_announce_own(tx: &RawTx) {
    if let Err(e) = crate::core::with_runtime(|rt| {
        if stale_driver_thread() || rt.spv_side.is_none() {
            return Ok(());
        }
        if rt.spv_out {
            if !rt.pending_own.iter().any(|q| q.txid() == tx.txid()) {
                rt.pending_own.push(tx.clone());
            }
            return Ok(());
        }
        ensure_spv(rt)?;
        rt.spv
            .as_mut()
            .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?
            .announce_own(tx)
    }) {
        eprintln!("spv_announce_own: {e}");
    }
}

/// P6-X79 item 3: a peer answered the own send `id` with Core's
/// double-spend reject ([`crate::broadcast::conflict_reported`]). Mark its
/// ledger row so its own change is not offered to new sends while it stays
/// unconfirmed: on the runtime's ledger when it has one, else on the wallet
/// db (the runtime checked out, never wired, or not attached yet: the same
/// split as `spv_record_own`). Soft-fails (the send is out, recorded and
/// holding its coins; the mark only narrows coin selection): logged.
/// Public for the driver tests (both branches); the recorder calls it.
pub fn spv_note_conflict_reported(id: Txid) {
    if let Err(e) = crate::core::with_runtime(|rt| {
        if stale_driver_thread() {
            return Ok(());
        }
        if !rt.spv_out
            && let Some(spv) = rt.spv.as_mut()
            && spv.ledger.is_some()
        {
            return spv.note_conflict_reported(id);
        }
        let Some(db) = rt.db.as_ref() else {
            return Ok(()); // no wallet: nothing to mark
        };
        let mut ledger = open_ledger(db.path(), rt.params)
            .map_err(|e| CoreError::Other(format!("conflict mark ledger open: {e}")))?;
        ledger.note_conflict_reported(&id).map_err(map_ledger)?;
        Ok(())
    }) {
        eprintln!("spv_note_conflict_reported: {e}");
    }
}

/// The db-store half of [`spv_undo_own`] (the runtime is checked out, never
/// wired, or has not attached this wallet's ledger): undo the provisional
/// record on the wallet db and report whether the row is provably gone,
/// read from that same store. Emits `BalanceChanged` when it is (best
/// effort: a failed balance read is logged, the answer stays `true`). No
/// wallet: `false`.
fn undo_own_on_db(rt: &CoreRuntime, id: Txid) -> Result<bool, CoreError> {
    let Some(db) = rt.db.as_ref() else {
        return Ok(false);
    };
    let mut ledger = open_ledger(db.path(), rt.params)
        .map_err(|e| CoreError::Other(format!("own broadcast ledger open: {e}")))?;
    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: id })
        .map_err(map_ledger)?;
    let gone = ledger.status_of(&id).map_err(map_ledger)?.is_none();
    if gone {
        // P6-X56 (X45b-d2 review C4): the row is gone whatever this read
        // says. A failed read only costs the `BalanceChanged`; it must not
        // turn "undone" into "may still go through".
        match ledger.balances() {
            Ok(b) => rt.events.emit(Event::BalanceChanged(map_balances(b))),
            Err(e) => eprintln!("spv: balance read after an undone send failed: {e}"),
        }
    }
    Ok(gone)
}

/// P6-X01: the broadcast of a send this call chain had just recorded
/// ([`OwnRecord::New`]) failed in a way that proves the network did not
/// take it. Undo the record so the coins are spendable again (a rejected
/// send leaves no row, as before P6-X01). A row the network knows — a peer
/// relayed it, a lock or a block reached it — stays (the ledger decides,
/// `OwnBroadcastUndone`). Soft-fails: after an error the record stays, the
/// coins stay held, and the rebroadcast / 48 h rule settles it — never the
/// other way round.
///
/// P6-X26: with the runtime checked out the txid is queued BEFORE the db
/// write, and the put-back settles it on the stored runtime (its rebroadcast
/// registry follows the ledger). A failed write, in either branch, stays
/// queued and is tried again at the next put-back; the rebroadcast skips a
/// queued id meanwhile. The db-only undo emits `BalanceChanged` itself.
///
/// P6-X53 (fix-check T1): returns whether the row is provably gone, so the
/// caller tells the user "nothing was recorded" only when that is true. A
/// row the ledger kept, a write or read error, a stale thread or no wallet
/// all count as not gone (fail closed: the caution text, not the all-clear).
pub(crate) fn spv_undo_own(tx: &RawTx) -> bool {
    let id = tx.txid();
    match crate::core::with_runtime(|rt| {
        // P6-V24b: never write into the next Core's wallet.
        if stale_driver_thread() {
            return Ok(false);
        }
        rt.pending_own.retain(|q| q.txid() != id);
        // P6-X45b (review C1, money): the undo uses the store the record
        // used ([`spv_record_own`], the same test). A wallet in the slot
        // whose ledger the runtime has not attached was recorded on the db:
        // the runtime path would write nothing, answer `Ok`, and leave the
        // Pending row and the hold behind for the attach's reload to send
        // again. Such an undo takes the db store below.
        let mut unattached = false;
        if rt.spv_side.is_some() && !rt.spv_out {
            ensure_spv(rt)?;
            let wallet_present = rt.db.is_some();
            let spv = rt
                .spv
                .as_mut()
                .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
            if spv.ledger.is_some() || !wallet_present {
                let res = spv.undo_own(id).map(|()| spv.own_row_gone(&id));
                if res.is_err() && !rt.pending_undone.contains(&id) {
                    rt.pending_undone.push(id);
                }
                return res;
            }
            unattached = true;
        } else if rt.spv_side.is_some() && !rt.pending_undone.contains(&id) {
            rt.pending_undone.push(id);
        }
        // `gone` is read from the store the undo wrote to (X53 review C3).
        let res = undo_own_on_db(rt, id);
        if unattached {
            match res {
                // The row is gone: the send leaves the runtime's registry
                // too (an announce of an earlier attempt may have put it
                // there), so nothing rebroadcasts it.
                Ok(true) => {
                    if let Some(spv) = rt.spv.as_mut() {
                        spv.own.drop(id);
                        spv.hidden_start.remove(&id);
                    }
                }
                // The ledger kept the row (the network knows it): the
                // attach's reload registers it for the rebroadcast.
                Ok(false) => {}
                // A failed write is tried again after the attach
                // ([`settle_pending_undone`] waits for the ledger).
                Err(_) => {
                    if !rt.pending_undone.contains(&id) {
                        rt.pending_undone.push(id);
                    }
                }
            }
        }
        res
    }) {
        Ok(gone) => gone,
        Err(e) => {
            eprintln!("spv_undo_own: {e}");
            false
        }
    }
}

/// P6-F002 / P6-V40b: surface a sent tx's warnings
/// ([`crate::broadcast::send_warnings`]) — "Sent — waiting for the network
/// to confirm it" for an Unconfirmed send (with a peer's reject reason and
/// "this payment may still go through" when one rejected it), and "Sent to
/// one peer only". They ride the existing warning-style event
/// (`CoreWarning::Message`), which the GUI toast pump and the CLI surface
/// verbatim; no new event variant is introduced.
///
/// P6-X53 (fix-check T3, a1 Gemini F2): the warnings go on the Core's own
/// bus (`rt.events`, the bus the SPV runtime is built with and the one
/// [`spv_undo_own`] uses), never through `rt.spv`: that is `None` while a
/// pump round or the startup has the runtime checked out, and the caveats
/// were dropped then. Soft-fails only when there is no Core in the slot.
fn emit_broadcast_warnings(warnings: Vec<CoreWarning>) {
    if warnings.is_empty() {
        return;
    }
    let _ = crate::core::with_runtime(|rt| {
        for w in warnings {
            rt.events.emit(Event::Warning(w));
        }
        Ok(())
    });
}

/// The production [`WalletWatch`] for the process slot: watch/gap against
/// the live runtime (its `db`, `watch_only`, `gap`). `mark_paid` also
/// persists the resolved `addresses` row (P3-B4-11 item 4) so a restored
/// wallet's scan can record the coin afterwards.
///
/// P6-G09 (finding 058): every method re-enters `with_runtime` on the
/// calling thread — they must never run while `with_runtime` is on the
/// stack (the slot mutex is non-reentrant; that re-entry deadlocks the
/// thread, which froze the GUI). Callers holding the runtime work on it
/// directly instead, as [`spv_mark_address_used`] does now.
pub struct RuntimeWatch;

/// [`RuntimeWatch::mark_paid`]'s body on a runtime the caller holds
/// (P6-V41a: the driver tests run it on their own `CoreRuntime`).
///
/// Resolve the paid hash160 to (chain, index) within the current gap
/// window and mark it used — that is what grows the window. Imported
/// addresses are outside the gap policy: nothing to grow. P6-F016: one
/// lookup on the shared derived-address index — the pre-P6-F016 path
/// derived every window address from scratch until one matched (once per
/// watched output of every scanned transaction). The index is extended to
/// the current windows first, so coverage is identical.
pub(crate) fn mark_paid_in(rt: &mut CoreRuntime, hash: &Hash160) -> Result<(), CoreError> {
    mark_paid_floored_in(rt, hash, None).map(|_| ())
}

/// P6-X19 (X19-R finding 3): [`mark_paid_in`] with the scan's growth
/// floor. The window a restart sees is the STORED one (the address rows
/// and counters seed the gap policy), so when the paid row grows it and
/// `floor` is given, the row and `scan_growth_floor` (the lower of `floor`
/// and a stored one, `note_growth_floor`'s rule) commit in ONE transaction
/// on the wallet db. A failed transaction stores neither: on disk nothing
/// grew. The in-memory window keeps the mark, so the runtime sees the
/// wider watch and holds the floor itself (`SpvRuntime::mark_payees`)
/// until it is stored; a retried mark still finds the row missing and
/// floors it. Returns whether the floor was stored.
pub(crate) fn mark_paid_floored_in(
    rt: &mut CoreRuntime,
    hash: &Hash160,
    floor: Option<u64>,
) -> Result<bool, CoreError> {
    let Some(wo) = rt.watch_only.as_ref() else {
        return Ok(false);
    };
    for internal in [false, true] {
        let win = rt.gap.window(internal);
        wo.extend_window(internal, win.end)
            .map_err(|e| CoreError::Other(e.to_string()))?;
    }
    let Some((internal, idx)) = wo.lookup(hash) else {
        return Ok(false);
    };
    rt.gap.mark_used(internal, idx);
    let addr = wo
        .address(internal, idx, &rt.params)
        .map_err(|e| CoreError::Other(e.to_string()))?;
    // P3-B4-11 item 4: a restored wallet discovers a paid address only
    // through this callback — but `upsert_mined_utxos` records a coin only
    // for an `addresses` row it has. Persist the row (idempotent under
    // `UNIQUE(address)`) before returning, so the scan pass that follows
    // can keep the coin.
    let Some(db) = rt.db.as_ref() else {
        return Ok(false);
    };
    let (chain, side) = if internal {
        (crate::wallet_runtime::CHAIN_INTERNAL, "internal")
    } else {
        (crate::wallet_runtime::CHAIN_EXTERNAL, "external")
    };
    persist_paid_row(db.conn(), (chain, side), idx, &addr, floor)
        .map_err(|e| CoreError::Other(format!("persist paid address: {e}")))
}

/// [`mark_paid_floored_in`]'s writes. Without a floor: the address row
/// alone. With one: whether the row grows the stored window (its index at
/// or past `max(counter, highest row + 1)`, the seed
/// `next_external_index`/`next_internal_index` give the gap policy), the
/// row, and on growth the floor's min-update — one transaction (or the
/// caller's, when one is open on `conn`). Returns whether it stored the
/// floor.
fn persist_paid_row(
    conn: &rusqlite::Connection,
    (chain, side): (i64, &str),
    idx: u32,
    addr: &str,
    floor: Option<u64>,
) -> rusqlite::Result<bool> {
    let own_tx = floor.is_some() && conn.is_autocommit();
    if own_tx {
        conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    let wrote = (|| -> rusqlite::Result<bool> {
        let account = crate::wallet_runtime::DEFAULT_ACCOUNT as i64;
        let grows = match floor {
            None => false,
            Some(_) => {
                let counter = settings_get_on(conn, &format!("counter/{account}/{side}"))?
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                let max_row: Option<i64> = cached(
                    conn,
                    "SELECT MAX(derivation_index) FROM addresses WHERE account = ?1 AND chain = ?2",
                )?
                .query_row(rusqlite::params![account, chain], |r| r.get(0))?;
                i64::from(idx) >= counter.max(max_row.map_or(0, |m| m + 1))
            }
        };
        // P6-V41a: cached on the runtime's connection (once per watched
        // output of every scanned tx).
        cached(
            conn,
            "INSERT OR IGNORE INTO addresses\n                 (account, chain, derivation_index, address)\n                 VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(rusqlite::params![account, chain, idx as i64, addr])?;
        match floor {
            Some(f) if grows => {
                // P6-X69 (cursor rule 1): with the growing row itself.
                if settings_get_on(conn, RECHECK_CURSOR_KEY)?.is_some_and(|s| !s.is_empty()) {
                    settings_set_on(conn, RECHECK_CURSOR_KEY, "")?;
                }
                let cur = settings_get_on(conn, GROWTH_FLOOR_KEY)?
                    .as_deref()
                    .and_then(parse_growth_floor);
                let to = cur.map_or(f, |c| c.min(f));
                if cur != Some(to) {
                    settings_set_on(conn, GROWTH_FLOOR_KEY, &to.to_string())?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    })();
    if own_tx {
        let ended = match &wrote {
            Ok(_) => conn.execute_batch("COMMIT"),
            Err(_) => Ok(()),
        };
        if wrote.is_err() || ended.is_err() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        ended?;
    }
    wrote
}

/// Run `f` with the SPV runtime taken out of `rt` and `rt` as its wallet,
/// and put it back, also when `f` panics (P6-X69f, A7 review N1: like a round,
/// [`run_checked_out_with`]): `ensure_spv` must not build a second one.
fn catch_up_held<T>(
    rt: &mut CoreRuntime,
    f: impl FnOnce(&mut SpvRuntime, &HeldWatch<'_>) -> Result<T, CoreError>,
) -> Result<T, CoreError> {
    let spv = rt
        .spv
        .take()
        .ok_or_else(|| CoreError::Other("spv runtime missing".into()))?;
    let held = HeldWatch(Mutex::new(rt));
    let put_back = |spv| held.with(|rt| rt.spv = Some(spv));
    let (spv, out) = run_checked_out_with(spv, |spv| f(spv, &held), put_back);
    put_back(spv);
    out
}

/// P6-AS7 (A7 review C6): [`RuntimeWatch`] on a runtime the caller holds
/// (its SPV runtime taken out for the call): every method of `RuntimeWatch`
/// re-enters `with_runtime`.
struct HeldWatch<'a>(Mutex<&'a mut CoreRuntime>);

impl HeldWatch<'_> {
    fn with<T>(&self, f: impl FnOnce(&mut CoreRuntime) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

impl WalletWatch for HeldWatch<'_> {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        self.with(cached_watch_set)
    }

    fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
        self.with(|rt| rt.gap.mark_used(internal, index));
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        self.with(|rt| mark_paid_in(rt, hash))
            .map_err(|e| SpvError::Watch(e.to_string()))
    }

    fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
        self.with(|rt| mark_paid_floored_in(rt, hash, Some(floor)))
            .map_err(|e| SpvError::Watch(e.to_string()))
    }
}

impl WalletWatch for RuntimeWatch {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        // P6-V41a (finding 057 item 1): asked at every batch boundary —
        // rebuilt only when a key part moved.
        crate::core::with_runtime(|rt| {
            cached_watch_set(rt).map_err(|e| CoreError::Other(e.to_string()))
        })
        .map_err(|e| SpvError::Watch(e.to_string()))
    }

    fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
        crate::core::with_runtime(|rt| {
            rt.gap.mark_used(internal, index);
            Ok(())
        })
        .map_err(|e| SpvError::Watch(e.to_string()))
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        crate::core::with_runtime(|rt| mark_paid_in(rt, hash))
            .map_err(|e| SpvError::Watch(e.to_string()))
    }

    fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
        crate::core::with_runtime(|rt| mark_paid_floored_in(rt, hash, Some(floor)))
            .map_err(|e| SpvError::Watch(e.to_string()))
    }

    fn min_tx_height(&self) -> Option<u64> {
        // P6-A2k (PLAN §4.6): the header-prune keep floor — the lowest
        // confirming-block height of any wallet tx, read straight from the
        // ledger (a tx confirmed in a block carries its height; a dropped
        // one never did). `None` when there is no wallet (or no confirmed
        // tx) — the side then prunes to the checkpoint/ChainLock floors.
        crate::core::with_runtime(|rt| {
            let Some(db) = rt.db.as_ref() else {
                return Ok(None);
            };
            let min: Option<i64> = db
                .conn()
                .query_row(
                    "SELECT MIN(height) FROM transactions\n                 WHERE height IS NOT NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .ok();
            Ok(min.filter(|&h| h >= 0).map(|h| h as u64))
        })
        .ok()
        .flatten()
    }
}

/// Broadcaster decorator: records an own send into the SPV runtime (ledger
/// `OwnBroadcast` fact + rebroadcast registry, PLAN §5.9) and forwards it
/// to the inner broadcaster. This is how `Core::confirm` (frozen api.rs)
/// and the consolidation runner feed the runtime without a surface change.
///
/// P6-X01 (finding 103, the owner, 11-24): the record is written BEFORE the
/// inner broadcast (`spv_record_own`) — a kill during the broadcast
/// cannot forget the payment or free its coins. If the record cannot be
/// written, nothing is sent. Then:
/// - inner `Ok` (accepted or unconfirmed): the record stands and is
///   announced (`spv_announce_own`);
/// - inner `Err`: by the [`Broadcaster`] contract the network did not take
///   the tx (never written to a peer, or rejected by every peer it was
///   written to), so a record this call wrote is undone
///   (`spv_undo_own`) and the coins are spendable again. A record that
///   was already there (a rebroadcast) is never undone. P6-X53: a refusal
///   whose row the undo did not remove (kept by the ledger, or a failed
///   write) comes back as `CoreError::Other` ("... may still go through"),
///   never as `BroadcastRejected` ("nothing was recorded");
/// - the future is dropped, or the process dies: the record stays, and the
///   restart's reload, the rebroadcast and the 48 h rule settle it.
///
/// P6-F002: when the inner send comes back Unconfirmed (the tx reached a
/// peer but no echo or matching lock arrived within the budget), the
/// recorder still records it exactly like success (its inputs stay held;
/// the 48 h drop releases them if it never appears) and surfaces
/// "Sent — waiting for the network to confirm it" — never "failed".
///
/// The registration re-acquires the process slot — safe because callers
/// (`confirm`, `spv_rebroadcast_if_due`) always drop the guard before
/// awaiting the broadcast.
///
/// P6-X26 (a4G F3): a new record is "in flight" from its record until this
/// call ends (or its future is dropped); the steady rebroadcast skips it, so
/// no second copy goes out while this attempt may still undo the record.
pub struct RecordingBroadcaster {
    inner: Arc<dyn Broadcaster>,
}

/// P6-X26 (a4G F3): clears a record's in-flight mark when its first broadcast
/// ends (after the announce or the undo) or its future is dropped; the record
/// is then eligible for the rebroadcast and the 48 h rule like any own send.
struct InFlight(Txid);

impl Drop for InFlight {
    fn drop(&mut self) {
        let id = self.0;
        let _ = crate::core::with_runtime(|rt| {
            rt.own_in_flight.retain(|q| *q != id);
            Ok(())
        });
    }
}

impl RecordingBroadcaster {
    /// Wrap `inner`.
    ///
    /// P6-X83 (X56 review C3): `inner` must not record own sends itself. Two
    /// recording layers lose every caveat (the inner one finds the outer
    /// one's record, takes the notes and stays silent), so a debug build
    /// stops here. A wrapper between the two must forward
    /// [`Broadcaster::records_own_sends`].
    pub fn new(inner: Arc<dyn Broadcaster>) -> Self {
        debug_assert!(
            !inner.records_own_sends(),
            "RecordingBroadcaster::new: the inner broadcaster already records own sends"
        );
        Self { inner }
    }
}

impl std::fmt::Debug for RecordingBroadcaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingBroadcaster")
            .finish_non_exhaustive()
    }
}

impl Broadcaster for RecordingBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>>
    {
        Box::pin(async move {
            // P6-X01: the durable record first. Fail closed — a send the
            // wallet could not save is not sent.
            let recorded = spv_record_own(tx).map_err(|e| {
                CoreError::Other(format!(
                    "the send could not be saved, so nothing was sent: {e}"
                ))
            })?;
            // P6-X26 (a4G F3): a new record stays in flight (no steady
            // rebroadcast) until this attempt has announced or undone it.
            let _in_flight = (recorded == OwnRecord::New).then(|| InFlight(tx.txid()));
            let id = match self.inner.broadcast(tx).await {
                Ok(id) => id,
                Err(e) => {
                    if recorded != OwnRecord::New {
                        return Err(e);
                    }
                    let gone = spv_undo_own(tx);
                    // P6-X53 (fix-check T1): "nothing was recorded" (what the
                    // GUI and CLI append to a refusal, with the Priority offer
                    // for a fee one) holds only when the undo removed the row.
                    // A row the ledger kept (the network showed it) or an undo
                    // that could not be written leaves the send in Activity,
                    // its coins held: say it may still go through instead,
                    // from the two approved sentences (owner OK 11-26 17:3x).
                    return Err(match e {
                        CoreError::BroadcastRejected { reason, .. } if !gone => {
                            CoreError::Other(format!(
                                "{} ({reason}). {}.",
                                crate::broadcast::REFUSED_BY_TWO_PEERS,
                                crate::broadcast::MAY_STILL_GO_THROUGH
                            ))
                        }
                        other => other,
                    });
                }
            };
            // P6-F002: a send that reached a peer but was never echoed within
            // the budget is Unconfirmed — not "failed". The notes (that, a
            // one-peer write, a reject reason: P6-V40b) ride a side channel
            // (the frozen seam flattens the outcome to
            // `Result<Txid, CoreError>`), so read them here, exactly once.
            let notes = rl_spv::broadcast::take_send_notes(id);
            // The record stands for BOTH the Accepted and the Unconfirmed
            // outcome — a sent-but-unechoed tx stays in the registry like
            // success (its inputs stay held; the 48 h drop releases them if
            // it never appears). A tx the wallet already knew (a
            // rebroadcast) keeps the old idempotent registration.
            match recorded {
                OwnRecord::New => spv_announce_own(tx),
                OwnRecord::Known | OwnRecord::NoWallet => spv_register_own(tx),
            }
            // P6-X79 item 3: a peer reported a double spend. The send stays
            // (a 0x12 never undoes it), but its own change is kept out of
            // the next sends while it is unconfirmed. A rebroadcast's report
            // marks it too (silently, like its other notes).
            if crate::broadcast::conflict_reported(&notes) {
                spv_note_conflict_reported(id);
            }
            // P6-X53 (fix-check T3, a1 Fable F4): a steady rebroadcast of a
            // send the wallet already knew is silent on success; the first
            // send's caveats ("waiting for the network", "one peer only")
            // were shown once. The notes are still consumed above.
            if recorded != OwnRecord::Known {
                emit_broadcast_warnings(crate::broadcast::send_warnings(&notes));
            }
            Ok(id)
        })
    }

    fn records_own_sends(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// P6-F016 (card check): the watch set of a 500-address wallet (both
    /// gap windows 0..250 — max_used 200 + gap 50 per chain) is identical
    /// to a from-scratch derivation — same hashes, same order (external
    /// ascending, then internal ascending), no outpoints without a db.
    /// P6-X128: the Electrum proofs below a mainnet store's base anchor at
    /// the newest row of the table that store starts from. With Core's own
    /// list (its newest row is 1,352,257) a server refused every payment
    /// between that height and the base, and no Fast import of a key with
    /// one ever finished.
    #[test]
    fn x128_the_mainnet_proof_anchor_is_the_newest_table_row() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../rl-spv/checkpoints_mainnet.json"))
                .expect("the committed table parses");
        let rows = table["checkpoints"].as_array().expect("rows");
        let newest = rows.last().expect("a newest row");
        let warm = table["headers"].as_array().expect("warm window").len() as u64;
        let anchor = SpvRuntime::electrum_anchor(Chain::Mainnet).expect("an anchor");
        assert_eq!(Some(anchor.height), newest["height"].as_u64());
        assert_eq!(
            Some(anchor.root.to_display_hex().as_str()),
            newest["merkleRoot"].as_str()
        );
        // Every block below the lowest header a fresh store keeps is below
        // the anchor, so each has a proof to it.
        let core_newest = rl_spv::store::checkpoints::MAINNET
            .iter()
            .map(|c| c.height)
            .max()
            .expect("Core's list");
        let base = anchor.height - warm;
        assert!(core_newest < base, "the case this test is about");
    }

    #[test]
    fn p6_f016_watch_set_matches_scratch_for_500_address_wallet() {
        let dir = std::env::temp_dir().join(format!("p6f016-rt-{}", std::process::id()));
        let wallets_dir = dir.join("wallets");
        let cfg = crate::api::CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        };
        let rt = crate::wallet_runtime::CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir,
            wallets_dir,
            None,
            None,
            Arc::new(EventBus::new(64)),
        )
        .expect("runtime assembles without a wallet");
        let mut rt = rt;
        let kc =
            rl_wallet::keys::Keychain::from_seed(&[0u8; 64], &Params::REGTEST).expect("keychain");
        rt.watch_only = Some(
            rl_wallet::keys::WatchOnly::from_xpub(
                &kc.xpub_for_account(0).expect("xpub").to_string(),
                0,
                &Params::REGTEST,
            )
            .expect("import"),
        );
        // max_used 200 on each chain → next_address_index = 200 + 50 =
        // 250 per chain: a 500-address wallet (both gap windows 0..250).
        for i in 0..201u32 {
            rt.gap.mark_used(false, i);
            rt.gap.mark_used(true, i);
        }
        assert_eq!(rt.gap.window(false), 0..250u32);
        assert_eq!(rt.gap.window(true), 0..250u32);
        let ws = watch_set(&rt).expect("watch_set");
        let wo = rt.watch_only.as_ref().expect("watch-only cache");
        // The pre-P6-F016 algorithm: derive every window address from
        // scratch, in the same order.
        let mut want: Vec<Hash160> = Vec::with_capacity(500);
        for internal in [false, true] {
            for i in rt.gap.window(internal) {
                let pk = wo.derive_pub_key(internal, i).expect("scratch").public_key;
                want.push(Hash160::from_stored(rl_primitives::hash::hash160(
                    &pk.serialize(),
                )));
            }
        }
        assert_eq!(
            ws.hash160s, want,
            "watch set must equal from-scratch, in order"
        );
        assert!(ws.outpoints.is_empty(), "no db → no outpoints");

        // A second call reads the already-built index: identical result.
        let ws2 = watch_set(&rt).expect("watch_set again");
        assert_eq!(ws2.hash160s, want, "second read must be identical");
    }

    #[test]
    fn own_txs_drop_after_48h_but_not_before() {
        let mut own = OwnTxs::default();
        let t = minimal_tx();
        assert!(own.register(&t, 1000));
        assert!(!own.register(&t, 2000)); // re-register is a no-op
        assert_eq!(
            own.due_for_drop(1000 + OWN_DROP_SECS - 1),
            Vec::<Txid>::new()
        );
        assert_eq!(own.due_for_drop(1000 + OWN_DROP_SECS), vec![t.txid()]);
        own.drop(t.txid());
        assert!(own.is_empty());
    }

    /// P6-AS4-f1 (review F1): a refused create leaves the re-send set only.
    /// The 48 h drop, which frees its coins, still finds it.
    #[test]
    fn own_txs_refused_is_not_resent_and_still_drops_after_48h() {
        let mut own = OwnTxs::default();
        let t = minimal_tx();
        assert!(own.register(&t, 1000));
        own.refused(t.txid());
        assert!(own.unmined().is_empty(), "never re-sent");
        assert!(!own.any_unmined());
        assert!(own.is_tracked(t.txid()));
        assert_eq!(own.due_for_drop(1000 + OWN_DROP_SECS), vec![t.txid()]);
    }

    #[test]
    fn own_txs_mined_stops_tracking() {
        let t = minimal_tx();
        let mut own = OwnTxs::default();
        own.register(&t, 1);
        assert!(own.is_tracked(t.txid()));
        own.mined(t.txid());
        assert!(!own.is_tracked(t.txid()));
        assert!(own.unmined().is_empty());
    }

    /// P6-F002: the recorder reads the unconfirmed flag exactly once per
    /// confirm and returns `Ok` for BOTH outcomes — an Unconfirmed send is
    /// recorded like success (its inputs stay held, it joins the registry),
    /// never "failed". Consuming the flag is what gates the "waiting for
    /// confirmation" warning to fire exactly once. No process slot here
    /// (the guard empties it — since P6-X01 the record comes first and
    /// fails closed, so another test's Core must not be in the slot):
    /// with no Core there is nothing to record and the warning soft-fails;
    /// the recording + emission ride the runtime in production (covered by
    /// the own-row tests above and the `send_ev` pattern).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn unconfirmed_broadcast_is_recorded_and_the_flag_is_consumed_once() {
        let _g = crate::core::test_guard();
        struct FakeBroadcaster(Txid);
        impl Broadcaster for FakeBroadcaster {
            fn broadcast<'a>(
                &'a self,
                _tx: &'a RawTx,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>,
            > {
                let id = self.0;
                Box::pin(async move { Ok(id) })
            }
        }

        let tx = minimal_tx();
        let id = tx.txid();

        // Unconfirmed: the send reached a peer but nothing echoed back.
        rl_spv::broadcast::mark_unconfirmed(id);
        let rec = RecordingBroadcaster::new(std::sync::Arc::new(FakeBroadcaster(id)));
        let out = rec.broadcast(&tx).await.expect("Unconfirmed is a success");
        assert_eq!(out, id);
        assert!(
            !rl_spv::broadcast::take_unconfirmed(id),
            "the recorder consumed the flag exactly once"
        );

        // A confirmed re-confirm of the same txid: no flag, still Ok.
        let out2 = rec.broadcast(&tx).await.expect("confirmed is a success");
        assert_eq!(out2, id);
        assert!(!rl_spv::broadcast::take_unconfirmed(id));
    }

    /// P6-W7 (P5-FX-RB-R N1): the restart reload — an own row can reach
    /// relay ≥ 2 while still `Pending` (peers relayed our tx back: the
    /// ledger's `on_seen` grows `relay_peer_count` on ANY existing row),
    /// and the pre-marker filter (`relay_peer_count < 2`) missed exactly
    /// those rows: after a restart they were never re-registered, so they
    /// got no rebroadcast and the 48 h drop (registry-driven) never fired
    /// for them either. `on_own_broadcast` now marks the row
    /// (`transactions.is_own`, schema v7), so the reload reads exactly the
    /// own-unmined set — including a re-relayed row at two peers.
    #[test]
    fn restart_reload_picks_up_an_own_row_relayed_back_at_two() {
        use rl_primitives::address::Address;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-reload-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let mut ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");

        // One watched address so `on_seen` treats our tx as relevant
        // (a re-relay then grows its relay count).
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        let mut script = vec![0x76, 0xa9, 0x14];
        script.extend_from_slice(&h);
        script.extend_from_slice(&[0x88, 0xac]);
        let tx = RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![TxOut {
                script,
                value: 5000,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };

        // The previous session: we broadcast it (Pending, relay 0) and
        // two peers relayed it back — the row grows to relay 2 while
        // staying Pending (the corner row).
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
            .expect("own broadcast books");
        ledger
            .apply(&LedgerEvent::SeenUnconfirmed {
                tx: tx.clone(),
                peers: 2,
            })
            .expect("re-relay applies");
        let (status, relay): (String, i64) = ledger
            .db()
            .conn()
            .query_row(
                "SELECT status, relay_peer_count FROM transactions WHERE txid = ?1",
                rusqlite::params![tx.txid().as_bytes().to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row exists");
        assert_eq!(status, "Pending");
        assert_eq!(relay, 2, "the corner row: Pending with relay >= 2");

        // The restart: a fresh runtime (an empty registry) over the same
        // ledger. The startup reload must re-register the row.
        let (sender, _rx) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );
        let n = rt.reload_own_unmined().expect("the reload runs");
        assert_eq!(n, 1, "the re-relayed own row is re-registered");
        assert!(
            rt.own().is_tracked(tx.txid()),
            "it rejoins the rebroadcast registry (and the 48 h drop sweep)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-M5 (the owner's 11-21 Windows test): a coin our own send spends
    /// stays in the watch set until that send is Final. A send with no
    /// change pays none of our addresses, so this outpoint is the only
    /// element a peer's filtered block can match it by; before P6-M5 the
    /// coin left the set at broadcast and such a send stayed Pending.
    #[test]
    fn a_spent_coin_stays_watched_until_its_spending_tx_is_final() {
        let dir = std::env::temp_dir().join(format!(
            "p6m5-watch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        let wallets_dir = dir.join("wallets");
        std::fs::create_dir_all(&wallets_dir).expect("test dir");
        let path = wallets_dir.join("w.sqlite");
        let mut ledger = Ledger::create(&path, Params::REGTEST).expect("ledger creates");
        let ours = [7u8; 20];
        let addr = rl_primitives::address::Address::p2pkh(Hash160::from_stored(ours))
            .display(&Params::REGTEST);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");
        let p2pkh = |h: &[u8; 20]| {
            let mut s = vec![0x76, 0xa9, 0x14];
            s.extend_from_slice(h);
            s.extend_from_slice(&[0x88, 0xac]);
            s
        };
        let funding = RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![rl_primitives::tx::TxOut {
                script: p2pkh(&ours),
                value: 500_000,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        ledger
            .apply(&LedgerEvent::SeenUnconfirmed {
                tx: funding.clone(),
                peers: 2,
            })
            .expect("funding books");
        let coin = OutPoint {
            txid: funding.txid(),
            vout: 0,
        };
        // Our send of the whole coin to someone else: no change output.
        let send = RawTx {
            version: 2,
            tx_type: 0,
            inputs: vec![rl_primitives::tx::TxIn {
                prev_out: coin,
                script_sig: Vec::new(),
                sequence: 0xffff_ffff,
            }],
            outputs: vec![rl_primitives::tx::TxOut {
                script: p2pkh(&[4u8; 20]),
                value: 499_600,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx: send.clone() })
            .expect("send books");
        drop(ledger);

        let cfg = crate::api::CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        };
        let db = WalletDb::open(&path).expect("wallet db opens");
        let rt = crate::wallet_runtime::CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.clone(),
            wallets_dir,
            Some(db),
            Some("w".to_owned()),
            Arc::new(EventBus::new(64)),
        )
        .expect("runtime assembles");
        assert!(
            watch_set(&rt).expect("watch set").outpoints.contains(&coin),
            "a coin spent by an unmined own send stays watched"
        );

        // Once the send is Final, the coin may leave the set.
        let l = Ledger::open(&path, Params::REGTEST).expect("ledger reopens");
        l.db()
            .conn()
            .execute(
                "UPDATE transactions SET status = 'Final' WHERE txid = ?1",
                rusqlite::params![send.txid().as_bytes().to_vec()],
            )
            .expect("status set");
        assert!(
            !watch_set(&rt).expect("watch set").outpoints.contains(&coin),
            "a coin spent by a Final send leaves the set"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X168: `watch_set` marks only the outpoints the filters may leave
    /// out — a coin on a P2PKH address whose pubkey the build pushes (the
    /// derived coin); not a coin on an imported row whose pubkey is NULL,
    /// and not a coin on a P2SH address. The match set keeps all three.
    #[test]
    fn x168_watch_set_keys_only_p2pkh_coins_with_a_pubkey_in_the_build() {
        let dir = std::env::temp_dir().join(format!("p6x168-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir creates");
        let wallets_dir = dir.join("wallets");
        let net = Params::REGTEST;
        let path = dir.join("wallet.sqlite");
        let ledger = Ledger::create(&path, net).expect("ledger creates");

        // The derived coin's address: index 0 of the gap window, its pubkey
        // known to the build through `watch_only`.
        let kc = rl_wallet::keys::Keychain::from_seed(&[0u8; 64], &net).expect("keychain");
        let wo = rl_wallet::keys::WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &net,
        )
        .expect("watch-only imports");
        let pk = wo.derive_pub_key(false, 0).expect("derive").public_key;
        let derived_h = Hash160::from_stored(rl_primitives::hash::hash160(&pk.serialize()));
        let derived_addr = rl_primitives::address::Address::p2pkh(derived_h).display(&net);

        // An imported P2PKH row written before v12: its `pubkey` column is
        // NULL, so the build has no pubkey for the address.
        let imported_h = Hash160::from_stored([0xab; 20]);
        let imported_addr = rl_primitives::address::Address::p2pkh(imported_h).display(&net);
        // An imported P2SH row: no P2PKH payee at all.
        let p2sh_addr =
            rl_primitives::address::Address::p2sh(Hash160::from_stored([0xcd; 20])).display(&net);

        let conn = ledger.db().conn();
        conn.execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (?1, 0, 100, ?2)",
            rusqlite::params![IMPORTED_ACCOUNT as i64, &imported_addr],
        )
        .expect("imported P2PKH row inserts");
        conn.execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (?1, 0, 101, ?2)",
            rusqlite::params![IMPORTED_ACCOUNT as i64, &p2sh_addr],
        )
        .expect("imported P2SH row inserts");
        // One unspent coin on each address.
        for (i, addr) in [
            derived_addr.clone(),
            imported_addr.clone(),
            p2sh_addr.clone(),
        ]
        .iter()
        .enumerate()
        {
            let mut txid = [0u8; 32];
            txid[..4].copy_from_slice(&((i + 1) as u32).to_le_bytes());
            conn.execute(
                "INSERT INTO utxos (txid, vout, address, amount_sat, status, flags, is_coinbase) VALUES (?1, 0, ?2, 1000, 'Confirmed', 0, 0)",
                rusqlite::params![txid.to_vec(), addr],
            )
            .expect("coin books");
        }
        drop(ledger);

        let cfg = crate::api::CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        };
        let db = WalletDb::open(&path).expect("wallet db opens");
        let rt = crate::wallet_runtime::CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.clone(),
            wallets_dir,
            Some(db),
            Some("w".to_owned()),
            Arc::new(EventBus::new(64)),
        )
        .expect("runtime assembles");
        let mut rt = rt;
        rt.watch_only = Some(wo);

        let ws = watch_set(&rt).expect("watch set");
        let coin = |i: u32| {
            let mut t = [0u8; 32];
            t[..4].copy_from_slice(&i.to_le_bytes());
            OutPoint {
                txid: Hash256::from_stored(t),
                vout: 0,
            }
        };
        let derived_coin = coin(1);
        let imported_coin = coin(2);
        let p2sh_coin = coin(3);
        // The match set keeps every coin.
        for c in [derived_coin, imported_coin, p2sh_coin] {
            assert!(ws.outpoints.contains(&c), "match set keeps {c:?}");
        }
        assert!(
            ws.keyed.contains(&derived_coin),
            "a derived P2PKH coin (pubkey in the build) is keyed"
        );
        assert!(
            !ws.keyed.contains(&imported_coin),
            "an imported NULL-pubkey coin stays in the filters"
        );
        assert!(
            !ws.keyed.contains(&p2sh_coin),
            "a P2SH coin stays in the filters"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X168: the fallback classification (a key set above the IN-list
    /// cap — `cap = 0` here) marks the SAME coins as the one-statement
    /// path: the unspent coin on the keyed address AND the spent coin
    /// whose spending tx is not `Final` yet (P6-M5); never the coin on
    /// the other address.
    #[test]
    fn x168_keyed_classification_fallback_marks_the_same_coins() {
        let dir = std::env::temp_dir().join(format!("p6x168-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir creates");
        let net = Params::REGTEST;
        let path = dir.join("wallet.sqlite");
        let ledger = Ledger::create(&path, net).expect("ledger creates");

        // One keyed address (its pubkey known to a build) and one other.
        let kc = rl_wallet::keys::Keychain::from_seed(&[0u8; 64], &net).expect("keychain");
        let wo = rl_wallet::keys::WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &net,
        )
        .expect("watch-only imports");
        let pk = wo.derive_pub_key(false, 0).expect("derive").public_key;
        let keyed_h = Hash160::from_stored(rl_primitives::hash::hash160(&pk.serialize()));
        let keyed_addr = rl_primitives::address::Address::p2pkh(keyed_h).display(&net);
        let other_addr =
            rl_primitives::address::Address::p2pkh(Hash160::from_stored([0xef; 20])).display(&net);

        let conn = ledger.db().conn();
        let txid = |i: u32| {
            let mut t = [0u8; 32];
            t[..4].copy_from_slice(&i.to_le_bytes());
            t
        };
        let coin = |i: u32, addr: &str| {
            conn.execute(
                "INSERT INTO utxos (txid, vout, address, amount_sat, status, flags, is_coinbase) \
                 VALUES (?1, 0, ?2, 1000, 'Confirmed', 0, 0)",
                rusqlite::params![txid(i).to_vec(), addr],
            )
            .expect("coin books");
        };
        coin(1, &keyed_addr); // unspent, keyed
        coin(2, &other_addr); // unspent, not keyed
        coin(3, &keyed_addr); // spent by a not-yet-Final tx, keyed
        conn.execute(
            "INSERT INTO transactions (txid, status, time) VALUES (?1, 'Pending', 0)",
            rusqlite::params![txid(99).to_vec()],
        )
        .expect("spending tx books");
        conn.execute(
            "UPDATE utxos SET spent_by_txid = ?1 WHERE txid = ?2 AND vout = 0",
            rusqlite::params![txid(99).to_vec(), txid(3).to_vec()],
        )
        .expect("coin spends");
        drop(ledger);

        let db = WalletDb::open(&path).expect("wallet db opens");
        let keyed_addrs = std::collections::HashSet::from([keyed_addr.clone()]);
        let mut fallback = std::collections::HashSet::new();
        classify_keyed(&db, &keyed_addrs, 0, &mut fallback).expect("the fallback path classifies");
        let mut in_list = std::collections::HashSet::new();
        classify_keyed(&db, &keyed_addrs, 1, &mut in_list).expect("the IN-list path classifies");
        assert_eq!(fallback, in_list, "both paths mark the same coins");

        let op = |i: u32| OutPoint {
            txid: Hash256::from_stored(txid(i)),
            vout: 0,
        };
        assert!(fallback.contains(&op(1)), "the unspent keyed coin is keyed");
        assert!(
            fallback.contains(&op(3)),
            "the not-yet-Final spent coin stays keyed (P6-M5)"
        );
        assert!(
            !fallback.contains(&op(2)),
            "the other address's coin stays in the filters"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_watch_reports_new_elements_only() {
        let h1 = Hash160::of(&[7u8; 20]);
        let h2 = Hash160::of(&[8u8; 20]);
        let o = OutPoint {
            txid: Hash256::of(&[9u8; 32]),
            vout: 1,
        };
        let before = WatchSet {
            hash160s: vec![h1],
            outpoints: vec![o],
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let after = WatchSet {
            hash160s: vec![h1, h2],
            outpoints: vec![o],
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let added = diff_watch(&before, &after);
        assert_eq!(added, vec![WatchElement::Hash160(h2)]);
    }

    /// P6-W13 (P6-A2a-R, report-only): every startup `Sync(SyncProgress)`
    /// carried `peers: 0` while the side's scan peers worked — the counter
    /// was fed only by the never-run `on_new_peer` seam (removed here) and
    /// the steady round's `publish_peers` (which runs only after startup).
    /// The startup phases now publish the side's facts themselves: a
    /// scripted two-batch scan whose handshaken peers are 0 through
    /// headers/finality, 3 at the first batch, and one that drops before
    /// the second batch — the progress carries 3 then 2, exactly ONE
    /// `PeersChanged` fires (during the scan), and the <1 s drop stays
    /// under the 1 s throttle.
    #[test]
    fn startup_scan_counts_live_peers_and_throttles_peers_changed() {
        let _g = crate::core::test_guard(); // P6-G07: this test reaches the runtime slot
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        /// The card's scripted side: all phases no-op; the scan streams
        /// two batches and the handshaken peer facts change with them
        /// (0 → 3 at batch one, the one peer dropping before batch two).
        struct PeersScanSide {
            connected: AtomicU32,
            subnets: AtomicU32,
            scan_calls: AtomicUsize,
        }

        impl PeersScanSide {
            fn set_peers(&self, connected: u32, subnets: u32) {
                self.connected.store(connected, AtomicOrdering::SeqCst);
                self.subnets.store(subnets, AtomicOrdering::SeqCst);
            }
        }

        impl SpvSide for PeersScanSide {
            fn headers(&self) -> Result<HeaderPhase, SpvError> {
                Ok(HeaderPhase {
                    tip: 10,
                    hash: Hash256::of(&[7u8; 32]),
                    pow_verified_through: 10,
                    forked_at: None,
                    peers: 0,
                    agreed: true,
                })
            }

            fn sml(&self, tip: u64) -> Result<u64, SpvError> {
                Ok(tip)
            }

            fn sporks(&self) -> Result<(), SpvError> {
                Ok(())
            }

            fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
                Ok(ClPhase {
                    chainlocked_height: Some(10),
                    live: true,
                })
            }

            fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
                // The runtime drives the batched path (`scan_batch`,
                // overridden below); this is the single-pass shape — the
                // full range, the final peer facts.
                self.set_peers(2, 1);
                Ok(ScanPhase {
                    scanned: 10,
                    events: Vec::new(),
                    withheld: Vec::new(),
                })
            }

            fn scan_batch(&self, _watch: &WatchSet, _start: u64) -> Result<ScanBatch, SpvError> {
                let n = self.scan_calls.fetch_add(1, AtomicOrdering::SeqCst);
                // The peers land during the scan: three handshaken at the
                // first batch, one drops before the second.
                if n == 0 {
                    self.set_peers(3, 1);
                    Ok(ScanBatch {
                        scanned: 5,
                        events: Vec::new(),
                        withheld: Vec::new(),
                        done: false,
                    })
                } else {
                    self.set_peers(2, 1);
                    Ok(ScanBatch {
                        scanned: 10,
                        events: Vec::new(),
                        withheld: Vec::new(),
                        done: true,
                    })
                }
            }

            fn mempool(&self) -> Result<MempoolPhase, SpvError> {
                Ok(MempoolPhase { events: Vec::new() })
            }

            fn pump(&self) -> Vec<SpvEvent> {
                Vec::new()
            }

            fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
                Ok(())
            }

            fn peer_facts(&self) -> (u32, u32) {
                (
                    self.connected.load(AtomicOrdering::SeqCst),
                    self.subnets.load(AtomicOrdering::SeqCst),
                )
            }
        }

        struct OneWatch;

        impl WalletWatch for OneWatch {
            fn watch(&self) -> Result<WatchSet, SpvError> {
                Ok(WatchSet {
                    hash160s: vec![Hash160::of(&[9u8; 20])],
                    outpoints: Vec::new(),
                    keyed: Default::default(),
                    pubkeys: Vec::new(),
                })
            }

            fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
                Ok(())
            }
        }

        let side: Arc<dyn SpvSide> = Arc::new(PeersScanSide {
            connected: AtomicU32::new(0),
            subnets: AtomicU32::new(0),
            scan_calls: AtomicUsize::new(0),
        });
        let (tx, mut rx) = broadcast::channel::<Event>(64);
        let mut rt = SpvRuntime::new(Chain::Regtest, side, None, tx, Box::new(|| 1_000_000), None);

        rt.startup(&OneWatch)
            .expect("the startup sequence completes");

        let mut got = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            got.push(ev);
        }
        let syncs: Vec<(&SyncPhase, u32)> = got
            .iter()
            .filter_map(|ev| match ev {
                Event::Sync(s) => Some((&s.phase, s.peers)),
                _ => None,
            })
            .collect();

        // The scan's progress carries the phase's live peer count: 0
        // through the pre-scan markers, 3 at the first batch, 2 once the
        // peer drops mid-scan (P6-A2a-R saw all of these as 0).
        let scanning: Vec<u32> = syncs
            .iter()
            .filter(|(p, _)| **p == SyncPhase::Scanning)
            .map(|(_, peers)| *peers)
            .collect();
        assert_eq!(
            scanning,
            vec![0, 0, 3, 2],
            "the scan's SyncProgress counts the scan's live peers"
        );

        // `PeersChanged` fires in those phases too — exactly once: the
        // 3→2 drop lands under the 1 s throttle (the two publishes are
        // microseconds apart), while the counter itself refreshed both
        // times (the progress above proves it).
        let peers_changed: Vec<u32> = got
            .iter()
            .filter_map(|ev| match ev {
                Event::PeersChanged(p) => Some(p.connected),
                _ => None,
            })
            .collect();
        assert_eq!(
            peers_changed,
            vec![3],
            "one PeersChanged during the scan; the <1 s drop is throttled"
        );
        let first_scanning = got
            .iter()
            .position(|ev| matches!(ev, Event::Sync(s) if s.phase == SyncPhase::Scanning))
            .expect("a scan progress was emitted");
        let peers_changed_at = got
            .iter()
            .position(|ev| matches!(ev, Event::PeersChanged(_)))
            .expect("a PeersChanged was emitted");
        assert!(
            peers_changed_at > first_scanning,
            "the PeersChanged fired DURING the scan phase"
        );

        // The steady-state progress carries the reduced count.
        let last = syncs.last().copied().expect("a final sync progress");
        assert_eq!(last.0, &SyncPhase::SteadyState);
        assert_eq!(last.1, 2, "the steady progress carries the drop");
    }

    /// A minimal decodable tx: n32bitVersion `1` (version 1, type 0), no
    /// inputs, one zero-sat empty-script output, locktime 0.
    fn minimal_tx() -> RawTx {
        use rl_primitives::encoding::{Decodable, Decoder};
        let mut b = Vec::new();
        b.extend_from_slice(&1u32.to_le_bytes()); // n32bitVersion = 1
        b.push(0); // varint input count = 0
        b.push(1); // varint output count = 1
        b.extend_from_slice(&0i64.to_le_bytes()); // 0 sat
        b.push(0); // empty scriptPubKey
        b.extend_from_slice(&0u32.to_le_bytes()); // locktime
        RawTx::decode(&mut Decoder::new(&b)).expect("minimal tx decodes")
    }

    /// P6-X08 (finding 214): a pin refusal warns once per (server, offered
    /// key), so a third key offered after the user trusted a second one in
    /// the same session is not refused silently.
    #[test]
    fn a_cert_refusal_warns_once_per_server_and_offered_key() {
        let (tx, mut rx) = broadcast::channel::<Event>(16);
        let rt = SpvRuntime::new(
            Chain::Regtest,
            Arc::new(NullSide),
            None,
            tx,
            Box::new(|| 1_000_000),
            None,
        );
        let refused = |server: &str, seen: char| {
            rl_electrum::ElectrumError::Tls(Box::new(rl_electrum::CertRefused::Changed {
                server: server.into(),
                pinned: "a".repeat(64),
                seen: seen.to_string().repeat(64),
            }))
        };
        rt.note_cert_refusal(&refused("h.example:50002", 'b'));
        rt.note_cert_refusal(&refused("h.example:50002", 'b')); // same pair: quiet
        rt.note_cert_refusal(&refused("h.example:50002", 'c')); // a third key
        rt.note_cert_refusal(&refused("g.example:50002", 'b')); // another server
        rt.note_cert_refusal(&rl_electrum::ElectrumError::Timeout); // not a refusal
        let mut warned = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::Warning(CoreWarning::Message(m)) = ev {
                warned.push(m);
            }
        }
        assert_eq!(warned.len(), 3, "{warned:?}");
        assert!(
            warned
                .iter()
                .all(|m| crate::electrum_pins::is_refusal_message(m))
        );
    }

    /// A side whose phases are all no-ops — `on_event` never touches it.
    /// `pub(crate)`: the P5-X1 `gen_guard_tests` (core.rs) build a
    /// standalone runtime with it for the post-sequence store test.
    pub(crate) struct NullSide;

    impl SpvSide for NullSide {
        fn headers(&self) -> Result<HeaderPhase, SpvError> {
            Ok(HeaderPhase {
                tip: 0,
                hash: Hash256::of(&[0u8; 32]),
                pow_verified_through: 0,
                forked_at: None,
                peers: 0,
                agreed: false,
            })
        }

        fn sml(&self, tip: u64) -> Result<u64, SpvError> {
            Ok(tip)
        }

        fn sporks(&self) -> Result<(), SpvError> {
            Ok(())
        }

        fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
            Ok(ClPhase {
                chainlocked_height: None,
                live: false,
            })
        }

        fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
            Ok(ScanPhase {
                scanned: 0,
                events: Vec::new(),
                withheld: Vec::new(),
            })
        }

        fn mempool(&self) -> Result<MempoolPhase, SpvError> {
            Ok(MempoolPhase { events: Vec::new() })
        }

        fn pump(&self) -> Vec<SpvEvent> {
            Vec::new()
        }

        fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
            Ok(())
        }
    }

    /// P6-X65 (X45-d1 review C2): an attach that keeps failing is said once
    /// per spell — one [`ATTACH_FAILED_WARNING`], not one per round — and
    /// while it fails no `Sync` reads synced: a `SteadyState` report (the
    /// `Tip` arm's) goes out as `Scanning` from 0, every report with the
    /// reason. A landed attach ends the spell: reports go out as sent, and
    /// a later failure warns again. (The live path, a write-locked wallet
    /// db, is `restore_coverage::a_failing_attach_warns_once_and_never_reads_synced`.)
    #[test]
    fn x65_a_failing_attach_warns_once_per_spell_and_never_reads_synced() {
        let (tx, mut rx) = broadcast::channel::<Event>(64);
        let mut spv = SpvRuntime::new(
            Chain::Regtest,
            Arc::new(NullSide),
            None,
            tx,
            Box::new(|| 1_000_000),
            None,
        );
        spv.tip.height = 500;
        let mut drain = || {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
            out
        };
        let warnings = |evs: &[Event]| {
            evs.iter()
                .filter(|ev| {
                    matches!(ev, Event::Warning(CoreWarning::Message(m)) if m == ATTACH_FAILED_WARNING)
                })
                .count()
        };
        let syncs = |evs: &[Event]| -> Vec<(SyncPhase, u32, u32, Option<String>)> {
            evs.iter()
                .filter_map(|ev| match ev {
                    Event::Sync(p) => {
                        Some((p.phase, p.height, p.target_height, p.last_error.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        let reason = Some(ATTACH_FAILED_WARNING.to_owned());

        // Two failing rounds: one warning, and the snapshot is told that
        // nothing is scanned.
        spv.attach_failed();
        spv.attach_failed();
        let evs = drain();
        assert_eq!(warnings(&evs), 1, "two failures, one warning: {evs:?}");
        assert_eq!(
            syncs(&evs),
            vec![(SyncPhase::Scanning, 0, 500, reason.clone())]
        );
        // A tip in a failing round must not read synced.
        spv.emit_sync(SyncPhase::SteadyState, 500, 500, None);
        assert_eq!(
            syncs(&drain()),
            vec![(SyncPhase::Scanning, 0, 500, reason.clone())]
        );

        // The attach lands: reports go out as sent, with no reason.
        spv.attach_landed();
        spv.emit_sync(SyncPhase::SteadyState, 500, 500, None);
        let evs = drain();
        assert_eq!(warnings(&evs), 0);
        assert_eq!(syncs(&evs), vec![(SyncPhase::SteadyState, 500, 500, None)]);

        // A later failure is a new spell: it warns again.
        spv.attach_failed();
        let evs = drain();
        assert_eq!(warnings(&evs), 1, "a new spell warns again: {evs:?}");
        assert_eq!(syncs(&evs), vec![(SyncPhase::Scanning, 0, 500, reason)]);
    }

    /// P4-A7 decision 3 (B4-R2 N1): a bloom false positive's `Seen` drops the
    /// irrelevant tx in `on_seen` (no ledger row), so `apply_ledger` must not
    /// read a summary for a row that was never created — pre-fix that read
    /// errored and surfaced a spurious `event summary read` warning. The
    /// `BalanceChanged` after every apply still fires (the skip is only the
    /// per-tx read), and a relevant `Seen` (a row exists) still emits its
    /// `TxChanged`.
    #[test]
    fn seen_without_row_does_not_warn() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-nonrow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        // One watched address so `paying_tx` is relevant (its `Seen` creates a
        // row); `minimal_tx` pays an empty script and is NOT relevant (no row).
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        let paying_tx = |value: u64| -> RawTx {
            let mut script = vec![0x76, 0xa9, 0x14];
            script.extend_from_slice(&h);
            script.extend_from_slice(&[0x88, 0xac]);
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut { script, value }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        };

        let (sender, mut receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );

        fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
            out
        }

        // 1. A bloom false positive: `minimal_tx` pays an empty script, so
        //    `relevant_on` is false and `on_seen` creates no row. The summary
        //    read must be skipped — no `Warning` may surface (pre-fix it warned
        //    "event summary read: tx vanished…") and no `TxChanged` (there is
        //    no tracked tx). The `BalanceChanged` still fires.
        rt.on_event({
            let __x162 = minimal_tx();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        })
        .expect("irrelevant seen applies (dropped as not relevant)");
        let evs = drain(&mut receiver);
        assert!(
            !evs.iter().any(|ev| matches!(ev, Event::Warning(_))),
            "a no-row `Seen` must not warn; got {evs:?}"
        );
        assert!(
            !evs.iter().any(|ev| matches!(ev, Event::TxChanged(_))),
            "a no-row `Seen` must not emit a TxChanged; got {evs:?}"
        );
        assert!(
            evs.iter().any(|ev| matches!(ev, Event::BalanceChanged(_))),
            "the balance event still fires for an irrelevant `Seen`; got {evs:?}"
        );

        // 2. Positive control: a relevant `Seen` (pays the watched address)
        //    creates a row, so its summary read still happens and emits the
        //    `TxChanged` — the gate suppressed only the no-row case.
        let paying = paying_tx(5000);
        rt.on_event({
            let __x162 = paying.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        })
        .expect("relevant seen applies");
        let evs2 = drain(&mut receiver);
        assert!(
            evs2.iter().any(|ev| matches!(ev, Event::TxChanged(_))),
            "a relevant `Seen` (row exists) must emit its TxChanged; got {evs2:?}"
        );
        assert!(
            !evs2.iter().any(|ev| matches!(ev, Event::Warning(CoreWarning::Message(m)) if m.contains("event summary read"))),
            "a relevant `Seen` must not warn on its summary read; got {evs2:?}"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&paying.txid())
                .expect("status read"),
            Some(TxStatus::Unverified)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V43 (finding 049): a payment only one mempool peer can relay (the
    /// two-peer split) stays `Unverified`, and the runtime says why — the
    /// [`ONE_PEER_HINT`] warning, once per tx, only while the row is
    /// `Unverified` (not for a row a second relay made Pending, not for a tx
    /// with no row).
    #[test]
    fn seen_by_one_peer_says_why_once_while_unverified() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-onepeer-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");
        let paying_tx = |value: u64| -> RawTx {
            let mut script = vec![0x76, 0xa9, 0x14];
            script.extend_from_slice(&h);
            script.extend_from_slice(&[0x88, 0xac]);
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut { script, value }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        };
        let (sender, mut receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );
        fn hints(rx: &mut broadcast::Receiver<Event>) -> usize {
            let mut n = 0;
            while let Ok(ev) = rx.try_recv() {
                if matches!(&ev, Event::Warning(CoreWarning::Message(m)) if m == ONE_PEER_HINT) {
                    n += 1;
                }
            }
            n
        }

        // The round's one relay, then the watcher's one-peer reason.
        let one = paying_tx(5000);
        rt.on_event({
            let __x162 = one.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        })
        .expect("seen applies");
        rt.on_event(SpvEvent::SeenByOnePeer { txid: one.txid() })
            .expect("one-peer reason applies");
        assert_eq!(
            hints(&mut receiver),
            1,
            "the row says why it stays Unverified"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&one.txid())
                .expect("status read"),
            Some(TxStatus::Unverified),
            "one relay never makes it Pending"
        );
        // The next round re-reports it: no second hint for the same tx.
        rt.on_event(SpvEvent::SeenByOnePeer { txid: one.txid() })
            .expect("repeat applies");
        assert_eq!(hints(&mut receiver), 0, "once per tx");

        // A row a second relay made Pending: nothing to explain.
        let two = paying_tx(6000);
        rt.on_event({
            let __x162 = two.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        })
        .expect("pending seen applies");
        rt.on_event(SpvEvent::SeenByOnePeer { txid: two.txid() })
            .expect("stale reason applies");
        assert_eq!(hints(&mut receiver), 0, "a Pending row gets no hint");

        // No row at all (a bloom false positive): nothing to explain.
        rt.on_event(SpvEvent::SeenByOnePeer {
            txid: minimal_tx().txid(),
        })
        .expect("no-row reason applies");
        assert_eq!(hints(&mut receiver), 0, "no row, no hint");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P5-A3-F1: a `Tip` carries no txid, but its ledger apply flips Confirmed
    /// rows to Final (depth 6 + PoW coverage). Those flips must surface as
    /// `TxChanged` — one per row that actually changed, none when nothing
    /// flips — or the screens keep showing "Confirmed" forever (P5-A3-E found
    /// this in the live test). Mirrors the reorg path's pre-apply enumeration
    /// (`rolled_back_txids` → `emit_rolled`).
    #[test]
    fn tip_flip_emits_txchanged_only_for_changed_rows() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-tipflip-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        // One watched address so the mined tx is relevant (a row is created).
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        let script = {
            let mut s = vec![0x76, 0xa9, 0x14];
            s.extend_from_slice(&h);
            s.extend_from_slice(&[0x88, 0xac]);
            s
        };
        let paying = RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![TxOut {
                script,
                value: 5000,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };

        let (sender, mut receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );

        fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
            out
        }

        // The tx is mined at height 10 → Confirmed (one TxChanged for the Mined).
        rt.on_event({
            let __x162 = paying.clone();
            SpvEvent::ScanTx {
                txid: __x162.txid(),
                tx: __x162,
                height: 10,
                block_hash: Hash256::of(&[0xAAu8; 32]),
            }
        })
        .expect("mined applies");
        let evs = drain(&mut receiver);
        let changed: Vec<_> = evs
            .iter()
            .filter_map(|ev| match ev {
                Event::TxChanged(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            changed.len(),
            1,
            "the Mined emits one TxChanged; got {evs:?}"
        );
        assert_eq!(changed[0].status, crate::api::TxStatus::Confirmed);

        // A tip six deep with the PoW frontier covering the 6th confirmation
        // (height 15 ≥ 10 + 5): the row flips Confirmed → Final, so EXACTLY ONE
        // TxChanged carries the new state.
        rt.on_event(SpvEvent::Tip {
            height: 15,
            hash: Hash256::of(&[1u8; 32]),
            pow_verified_through: 15,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("tip applies");
        let evs = drain(&mut receiver);
        let changed: Vec<_> = evs
            .iter()
            .filter_map(|ev| match ev {
                Event::TxChanged(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            changed.len(),
            1,
            "a tip that flips the row emits exactly one TxChanged; got {evs:?}"
        );
        assert_eq!(changed[0].txid, paying.txid());
        assert_eq!(changed[0].status, crate::api::TxStatus::Final);
        assert!(
            !evs.iter().any(|ev| matches!(ev, Event::Warning(_))),
            "the flip must not warn; got {evs:?}"
        );

        // One more tip (height 16): the row is already Final, nothing flips —
        // NO TxChanged (no per-block event per row).
        rt.on_event(SpvEvent::Tip {
            height: 16,
            hash: Hash256::of(&[2u8; 32]),
            pow_verified_through: 16,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("second tip applies");
        let evs = drain(&mut receiver);
        assert!(
            !evs.iter().any(|ev| matches!(ev, Event::TxChanged(_))),
            "a tip that flips nothing must emit no TxChanged; got {evs:?}"
        );
        assert!(
            !evs.iter().any(|ev| matches!(ev, Event::Warning(_))),
            "the no-flip tip must not warn; got {evs:?}"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&paying.txid())
                .expect("status read"),
            Some(TxStatus::Final)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X64b (X64-DIAG Fix 1): a scan-delivered bloom false positive — a
    /// tx that cannot touch the wallet (no row for it, pays nothing we
    /// watch, spends nothing we hold) — costs NO ledger work: no
    /// `transactions` row and no change-counter bump (the bump rebuilds the
    /// cached watch set, so a full-scan batch of non-matching txs was
    /// rebuilding it on every tx). And a REAL wallet tx in the same scanned
    /// range still books: a payment to the watched address lands a
    /// Confirmed row and exactly one counter bump.
    #[test]
    fn scan_false_positive_costs_no_ledger_work() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;
        use rl_wallet::ledger::change_counter;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-x64b-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        // One watched address — the wallet's only interest, so every other
        // tx is a false positive.
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        fn p2pkh(h: [u8; 20]) -> Vec<u8> {
            let mut s = vec![0x76, 0xa9, 0x14];
            s.extend_from_slice(&h);
            s.extend_from_slice(&[0x88, 0xac]);
            s
        }
        fn paying(script: Vec<u8>, value: u64) -> RawTx {
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut { script, value }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        }
        let counter_of = |rt: &SpvRuntime| {
            change_counter(rt.ledger.as_ref().expect("ledger open").db().conn())
                .expect("counter reads")
        };

        let (sender, _receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );

        let fp_h = [9u8; 20];
        let fp = paying(p2pkh(fp_h), 100);
        let c0 = counter_of(&rt);

        // The false positive: no row, no counter bump.
        rt.on_event({
            let __x162 = fp.clone();
            SpvEvent::ScanTx {
                txid: __x162.txid(),
                tx: __x162,
                height: 10,
                block_hash: Hash256::of(&[0xBB; 32]),
            }
        })
        .expect("false positive applies");
        assert_eq!(
            counter_of(&rt),
            c0,
            "a false positive must not bump the change counter"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&fp.txid())
                .expect("status read"),
            None,
            "a false positive books no row"
        );

        // A REAL wallet tx in the same scanned range still books: one row,
        // one bump.
        let real = paying(p2pkh(h), 5000);
        rt.on_event({
            let __x162 = real.clone();
            SpvEvent::ScanTx {
                txid: __x162.txid(),
                tx: __x162,
                height: 11,
                block_hash: Hash256::of(&[0xCC; 32]),
            }
        })
        .expect("real tx applies");
        assert_eq!(
            counter_of(&rt),
            c0 + 1,
            "a real wallet tx bumps exactly once"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&real.txid())
                .expect("status read"),
            Some(TxStatus::Confirmed),
            "a real wallet tx in a scanned range can never be missed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X64b-f1 item 3: the real in-batch spend, at the
    /// `apply_scan_batch_with_marker` level — one batch holding a payment
    /// to the watched address, three bloom false positives and a spend of
    /// that payment, applied in ONE transaction. Both wallet txs book
    /// Confirmed with their OWN confirming block's time (the spend does
    /// not inherit the payment's time), the false positives leave no row,
    /// and the batch's marker commits with the rows.
    #[test]
    fn apply_scan_batch_books_the_in_batch_spend_with_block_times() {
        use rl_primitives::address::Address;
        use rl_primitives::tx::{TxIn, TxOut, Txid};

        fn p2pkh(h: [u8; 20]) -> Vec<u8> {
            let mut s = vec![0x76, 0xa9, 0x14];
            s.extend_from_slice(&h);
            s.extend_from_slice(&[0x88, 0xac]);
            s
        }
        fn build(ins: &[(Txid, u32)], outs: &[(Vec<u8>, u64)]) -> RawTx {
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: ins
                    .iter()
                    .map(|(t, v)| TxIn {
                        prev_out: OutPoint { txid: *t, vout: *v },
                        script_sig: Vec::new(),
                        sequence: 0xFFFF_FFFF,
                    })
                    .collect(),
                outputs: outs
                    .iter()
                    .map(|(s, v)| TxOut {
                        script: s.clone(),
                        value: *v,
                    })
                    .collect(),
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-x64b-f1-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let path = dir.join("wallet.sqlite");
        let mut ledger = Ledger::create(&path, net).expect("ledger creates");
        // One watched address — the wallet's only interest, so the three
        // payments to other addresses are false positives.
        let ours_h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(ours_h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        // Block times for heights 10 and 11. The retention policy keeps a
        // non-mined height only while it is the newest, so seed a mined
        // row at 10 first, then record both times.
        ledger
            .apply(&LedgerEvent::Mined {
                tx: build(&[], &[(p2pkh(ours_h), 50_000)]),
                height: 10,
                block_hash: Hash256::of(&[1u8; 32]),
            })
            .expect("seed books at height 10");
        ledger
            .note_header_times(&[(10, 1000)])
            .expect("height 10's time records");
        ledger
            .note_header_times(&[(11, 2000)])
            .expect("height 11's time records");

        // The batch: a payment to us (height 10), three false positives
        // (height 10) and a spend of that payment (height 11).
        let f1_h = [9u8; 20];
        let f2_h = [10u8; 20];
        let f3_h = [11u8; 20];
        let pay = build(&[], &[(p2pkh(ours_h), 5000)]);
        let fp1 = build(&[], &[(p2pkh(f1_h), 100)]);
        let fp2 = build(&[], &[(p2pkh(f2_h), 100)]);
        let fp3 = build(&[], &[(p2pkh(f3_h), 100)]);
        let spend = build(&[(pay.txid(), 0)], &[(p2pkh(f1_h), 4000)]);
        let events = [
            {
                let __x162 = pay.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: 10,
                    block_hash: Hash256::of(&[0xAA; 32]),
                }
            },
            {
                let __x162 = fp1.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: 10,
                    block_hash: Hash256::of(&[0xAA; 32]),
                }
            },
            {
                let __x162 = fp2.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: 10,
                    block_hash: Hash256::of(&[0xAA; 32]),
                }
            },
            {
                let __x162 = fp3.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: 10,
                    block_hash: Hash256::of(&[0xAA; 32]),
                }
            },
            {
                let __x162 = spend.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: 11,
                    block_hash: Hash256::of(&[0xBB; 32]),
                }
            },
        ];

        let (sender, _receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        )
        .with_wallet_db(Some(path.clone()));

        rt.apply_scan_batch_with_marker(&events, Some(11))
            .expect("the batch stores");

        // A booked row's (status, height, time); a false positive has none.
        let row_of = |id: &Txid| match rt
            .ledger
            .as_ref()
            .expect("ledger open")
            .db()
            .conn()
            .query_row(
                "SELECT status, height, time FROM transactions WHERE txid = ?1",
                rusqlite::params![id.as_bytes().to_vec()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => panic!("row read: {e}"),
        };

        // Both wallet txs: Confirmed, each with its OWN block's time.
        assert_eq!(
            row_of(&pay.txid()),
            Some(("Confirmed".into(), Some(10), 1000)),
            "the payment books Confirmed with its block's time"
        );
        assert_eq!(
            row_of(&spend.txid()),
            Some(("Confirmed".into(), Some(11), 2000)),
            "the in-batch spend books Confirmed with ITS OWN block's time"
        );
        // The three false positives: no row.
        for fp in [&fp1, &fp2, &fp3] {
            assert_eq!(row_of(&fp.txid()), None, "a false positive books no row");
        }
        // The batch's marker committed with its rows (one transaction).
        let stored: String = rt
            .ledger
            .as_ref()
            .expect("ledger open")
            .db()
            .conn()
            .query_row(
                "SELECT value FROM settings WHERE key = 'scanned_height'",
                [],
                |r| r.get(0),
            )
            .expect("marker stored");
        assert_eq!(stored, "11", "the batch's marker stored with its rows");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X150: a batch stores its block times in one write and leaves the
    /// rows, the times and the balance exactly as the events one by one do:
    /// two payments in one block, a false positive, and a spend that only the
    /// batch itself makes the wallet's.
    #[test]
    fn x150_a_batch_stores_its_block_times_once() {
        use rl_primitives::address::Address;
        use rl_primitives::block::BlockHash;
        use rl_primitives::tx::{TxIn, TxOut, Txid};

        fn p2pkh(h: [u8; 20]) -> Vec<u8> {
            let mut s = vec![0x76, 0xa9, 0x14];
            s.extend_from_slice(&h);
            s.extend_from_slice(&[0x88, 0xac]);
            s
        }
        let build = |ins: &[(Txid, u32)], to: [u8; 20], value: u64| RawTx {
            version: 2,
            tx_type: 0,
            inputs: ins
                .iter()
                .map(|(t, v)| TxIn {
                    prev_out: OutPoint { txid: *t, vout: *v },
                    script_sig: Vec::new(),
                    sequence: 0xFFFF_FFFF,
                })
                .collect(),
            outputs: vec![TxOut {
                script: p2pkh(to),
                value,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        let net = Params::for_chain(Chain::Regtest);
        let (ours, other) = ([17u8; 20], [18u8; 20]);
        let run = |tag: &str, batch: bool| {
            let dir = std::env::temp_dir().join(format!(
                "rl-core-spv-x150-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("clock is post-epoch")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("test dir");
            let mut store = Store::open_cold(&dir, 0).expect("store opens cold");
            let mut hashes = Vec::new();
            let mut prev = BlockHash::ZERO;
            for i in 0..=10u32 {
                let h = BlockHeader {
                    version: 4,
                    prev_block: prev,
                    merkle_root: Hash256::of(&i.to_le_bytes()),
                    time: 1_700_000_000 + 120 * i,
                    bits: 0x2000_1fff,
                    nonce: i,
                };
                store.append(&h).expect("append links");
                prev = h.hash();
                hashes.push(prev);
            }
            store.close().expect("chain flushes");
            let path = dir.join("wallet.sqlite");
            let ledger = Ledger::create(&path, net).expect("ledger creates");
            ledger
                .db()
                .conn()
                .execute(
                    "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                    rusqlite::params![Address::p2pkh(Hash160::from_stored(ours)).display(&net)],
                )
                .expect("address row inserts");
            let (sender, _rx) = broadcast::channel(64);
            let mut rt = SpvRuntime::new(
                Chain::Regtest,
                Arc::new(NullSide),
                None,
                sender,
                Box::new(|| 1_800_000_000),
                Some(ledger),
            )
            .with_wallet_db(Some(path))
            .with_chain_dir(dir.clone());
            let p3 = build(&[], ours, 3_000);
            let p5a = build(&[], ours, 5_000);
            let p5b = build(&[], ours, 5_500);
            let spend = build(&[(p3.txid(), 0)], other, 2_900);
            let (p8, p9) = (build(&[], ours, 8_000), build(&[], ours, 9_000));
            let events: Vec<SpvEvent> = [
                (p3, 3usize),
                (build(&[], other, 100), 4),
                (p5a, 5),
                (p5b, 5),
                (spend, 6),
                (p8, 8),
                (p9, 9),
            ]
            .into_iter()
            .map(|(tx, h)| {
                let __x162 = tx;
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: h as u64,
                    block_hash: hashes[h],
                }
            })
            .collect();
            if batch {
                rt.apply_scan_batch_with_marker(&events, Some(9))
                    .expect("the batch stores");
            } else {
                for ev in events {
                    rt.on_event(ev).expect("the event applies");
                }
            }
            let ledger = rt.ledger.as_ref().expect("ledger open");
            let conn = ledger.db().conn();
            let setting = |key: &str| -> String {
                conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                    r.get(0)
                })
                .expect("setting")
            };
            let rows: Vec<(Option<i64>, i64, String)> = {
                let mut q = conn
                    .prepare("SELECT height, time, status FROM transactions ORDER BY height, txid")
                    .expect("prepare");
                q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .expect("query")
                    .collect::<Result<_, _>>()
                    .expect("rows")
            };
            let out = (
                setting("ledger.header_times"),
                rows,
                ledger.balances().expect("balances"),
            );
            let counter: u64 = setting("ledger.change_counter").parse().expect("number");
            let _ = std::fs::remove_dir_all(&dir);
            (out, counter)
        };
        let (one, single_writes) = run("single", false);
        let (all, batch_writes) = run("batch", true);
        assert_eq!(one, all);
        assert_eq!(
            all.0, "3:1700000360,5:1700000600,6:1700000720,8:1700000960,9:1700001080",
            "the false positive's height is not stored"
        );
        assert_eq!(all.1.len(), 6);
        assert_eq!(all.1[0].1, 1_700_000_360, "the block's time");
        // Six applies, and a write of the times per height one by one (3, 5,
        // 6, 8, 9); in the batch one for 3, 5, 8 and 9 together and one for
        // 6, after which 8 is not written again.
        assert_eq!((single_writes, batch_writes), (11, 8));
    }

    /// P3-B4-9 / P3-B4-F1: `Locked` only advances live rows. The regtest
    /// harness delivers the IS lock before the second peer's `Seen` (the
    /// row is still `Unverified`). A later `rl-cli sync` process re-delivers
    /// the lock with a fresh runtime whose mempool cache is empty: the row
    /// may be already `Instant` (the previous process locked it), or still
    /// `Unverified` (it exited after a single `Seen`) — pre-fix that
    /// replayed lock hit the ledger's `InvalidTransition` (cache miss
    /// skipped the promotion) and the CLI's 5 s retry loop spun forever;
    /// now it reads the stored raw tx and completes the promotion. It may
    /// also belong to a bloom false positive that never created a row
    /// (an `UnknownTx` pre-fix).
    #[test]
    fn locked_promotes_unverified_and_ignores_terminal_or_absent_rows() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-locked-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        // A known receive address so an incoming tx is relevant
        // (`on_seen` tracks it).
        let h = [7u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        let paying_tx = |value: u64| -> RawTx {
            let mut script = vec![0x76, 0xa9, 0x14];
            script.extend_from_slice(&h);
            script.extend_from_slice(&[0x88, 0xac]);
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut { script, value }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        };

        let (sender, _rx) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side.clone(),
            None,
            sender.clone(),
            Box::new(|| 1_000_000),
            Some(ledger),
        );

        // 1. No row at all (bloom false positive: `on_seen` dropped it as
        //    not relevant) → the lock is noise, not an `UnknownTx` error.
        let stranger = Hash256::of(&[9u8; 32]);
        rt.on_event(SpvEvent::Locked { txid: stranger })
            .expect("no-row lock is a no-op");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&stranger)
                .expect("status read"),
            None,
            "no row is created for an untracked tx"
        );

        // 2. The harness order: one `Seen` (row → Unverified), then the
        //    lock before any second `Seen` → the quorum-verified lock
        //    promotes Unverified → Pending, then Instant.
        let tx1 = paying_tx(5000);
        rt.on_event({
            let __x162 = tx1.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        })
        .expect("one-peer seen applies");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx1.txid())
                .expect("status read"),
            Some(TxStatus::Unverified),
            "one peer ⇒ Unverified before the lock"
        );
        rt.on_event(SpvEvent::Locked { txid: tx1.txid() })
            .expect("lock on an Unverified row promotes and locks");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx1.txid())
                .expect("status read"),
            Some(TxStatus::Instant)
        );

        // 3. Row at Pending (two peers saw it) → the lock lands as usual.
        let tx2 = paying_tx(6000);
        rt.on_event({
            let __x162 = tx2.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        })
        .expect("two-peer seen applies");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx2.txid())
                .expect("status read"),
            Some(TxStatus::Pending)
        );
        rt.on_event(SpvEvent::Locked { txid: tx2.txid() })
            .expect("lock on a Pending row");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx2.txid())
                .expect("status read"),
            Some(TxStatus::Instant)
        );

        // 4. A later `rl-cli sync` process re-delivers the lock with the
        //    tx still in the mempool (row already Instant) → no-op, not
        //    `InvalidTransition`.
        rt.on_event(SpvEvent::Locked { txid: tx1.txid() })
            .expect("re-lock on a terminal row is a no-op");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx1.txid())
                .expect("status read"),
            Some(TxStatus::Instant)
        );

        // 5. P3-B4-F1: process 1 exits after a single `Seen`, leaving
        //    its row saved `Unverified`. One more one-peer `Seen` stages
        //    exactly that shape (`tx5` → Unverified, cached only in this
        //    runtime), then the process exits — dropping the runtime
        //    takes the cache with it. The next `rl-cli sync` opens a
        //    fresh runtime over the same ledger (`Ledger::open`, the
        //    real restart path) and the watcher replays the IS lock with
        //    no `Seen` behind it. Pre-fix the cache miss skipped the
        //    promotion and `InstantLocked` hit the `Unverified` row →
        //    `InvalidTransition`, which made `cmd_sync` retry the lock
        //    forever. Now the lock reads the stored raw tx and ends
        //    `Instant`.
        let tx5 = paying_tx(7000);
        rt.on_event({
            let __x162 = tx5.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        })
        .expect("one-peer seen applies");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx5.txid())
                .expect("status read"),
            Some(TxStatus::Unverified),
            "the row the previous process leaves behind is Unverified"
        );
        drop(rt);
        let ledger2 = Ledger::open(dir.join("wallet.sqlite"), net).expect("reopened ledger loads");
        let mut rt2 = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger2),
        );
        assert!(
            !rt2.mempool_txs.contains_key(&tx5.txid()),
            "the fresh runtime's mempool cache is empty"
        );
        rt2.on_event(SpvEvent::Locked { txid: tx5.txid() })
            .expect("replayed lock on a saved Unverified row applies");
        assert_eq!(
            rt2.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx5.txid())
                .expect("status read"),
            Some(TxStatus::Instant),
            "replayed lock reads the stored raw tx and ends Instant"
        );
    }

    /// P3-H1 (Fable F14): a `Gone` arrives for a tx proven mined in a
    /// block BELOW the tip. Pre-fix the arm booked the row at `self.tip`
    /// (height 100, the tip's hash); now it books the PROVEN block's
    /// height/hash, as carried by the event.
    #[test]
    fn gone_below_tip_books_the_row_at_the_proven_height() {
        use rl_primitives::address::Address;
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-gone-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        // A known receive address so the incoming tx is relevant.
        let h = [11u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");

        let mut script = vec![0x76, 0xa9, 0x14];
        script.extend_from_slice(&h);
        script.extend_from_slice(&[0x88, 0xac]);
        let tx = RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![TxOut {
                script,
                value: 4200,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        let txid = tx.txid();

        let (sender, _rx) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender.clone(),
            Box::new(|| 1_000_000),
            Some(ledger),
        );

        // Tip at 100 — far above the block that proves the tx.
        let tip_hash = Hash256::of(&[100u8; 32]);
        rt.on_event(SpvEvent::Tip {
            height: 100,
            hash: tip_hash,
            pow_verified_through: 100,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("tip applies");
        // Two peers saw it (Pending), then its merkleblock — proven
        // against a stored header — says it mined at 42.
        rt.on_event({
            let __x162 = tx.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        })
        .expect("two-peer seen applies");
        let proven_hash = Hash256::of(&[42u8; 32]);
        rt.on_event(SpvEvent::Gone {
            txid,
            height: 42,
            block_hash: proven_hash,
        })
        .expect("gone books the row");

        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&txid)
                .expect("status read"),
            Some(TxStatus::Confirmed),
            "a tx proven below the tip is Confirmed (Final is the tip's job)"
        );
        // The row books the PROVEN block, not the tip: height 42 and the
        // proven hash — pre-fix both were the tip's.
        let (height, block_hash): (i64, Vec<u8>) = rt
            .ledger
            .as_ref()
            .expect("ledger open")
            .db()
            .conn()
            .query_row(
                "SELECT height, block_hash FROM transactions WHERE txid = ?1",
                rusqlite::params![txid.as_bytes().to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row reads");
        assert_eq!(height, 42, "the row books the proven height, not the tip");
        assert_eq!(
            block_hash,
            proven_hash.as_bytes().to_vec(),
            "the row books the proven block hash"
        );
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .confirms(&txid)
                .expect("confirms read"),
            Some(59),
            "59 confirmations deep at tip 100 (a tip booking would say 1)"
        );
        // A later tip finalizes it (depth 59 ≥ 6, PoW frontier covers the
        // 6th confirmation) — which a tip-booked row (confs 1) never
        // would.
        rt.on_event(SpvEvent::Tip {
            height: 100,
            hash: tip_hash,
            pow_verified_through: 100,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("second tip applies");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&txid)
                .expect("status read"),
            Some(TxStatus::Final),
            "the row at 42 is 59 deep — Final under the Final rule"
        );
    }

    /// Fable F18 (P4-A4-2): a HIGHER-HEIGHT REPLACEMENT branch — the side
    /// truncated the old chain out of the header store and stored the
    /// longer fork, with no explicit `Reorg` between the two tips — must
    /// roll back the rows mined in the orphaned blocks (the old
    /// height/hash heuristic missed it: 14 > 10 is not a backwards tip).
    /// A plain extension of the new chain must NOT reorg again.
    #[test]
    fn higher_branch_tip_rolls_back_rows_in_orphaned_blocks() {
        use rl_primitives::address::Address;
        use rl_primitives::block::{BlockHash, BlockHeader};
        use rl_primitives::network::Params;
        use rl_primitives::tx::TxOut;

        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-f18-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");

        // Synthetic headers (chain_forks' shape): the nonce drives both
        // the merkle root and the nonce field, so distinct nonces give
        // distinct hashes; the prev link is what the store verifies.
        let synth = |prev: BlockHash, nonce: u64| BlockHeader {
            version: 4,
            prev_block: prev,
            merkle_root: Hash256::of(&nonce.to_le_bytes()),
            time: 1_700_000_000,
            bits: 0x2000_1fff,
            nonce: (nonce % 0x100_000_000) as u32,
        };
        // Append `n` headers linked from `from` (their nonces from
        // `start_nonce`); returns their hashes, heights `len..len+n`.
        let build =
            |store: &mut Store, from: BlockHash, n: usize, start_nonce: u64| -> Vec<BlockHash> {
                let mut hs = Vec::with_capacity(n);
                let mut cur = from;
                for i in 0..n {
                    let h = synth(cur, start_nonce.wrapping_add(i as u64));
                    store.append(&h).expect("append links");
                    hs.push(h.hash());
                    cur = h.hash();
                }
                hs
            };
        // The OLD chain: blocks 0..=10 (base record 0 links from ZERO).
        let mut store = Store::open_cold(&dir, 0).expect("store opens cold");
        let old = build(&mut store, BlockHash::ZERO, 11, 7);
        store.close().expect("old chain flushes");

        let net = Params::for_chain(Chain::Regtest);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger creates");
        let h = [13u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(&net);
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![&addr],
            )
            .expect("address row inserts");
        let paying_tx = |value: u64| -> RawTx {
            let mut script = vec![0x76, 0xa9, 0x14];
            script.extend_from_slice(&h);
            script.extend_from_slice(&[0x88, 0xac]);
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut { script, value }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            }
        };

        let (sender, _rx) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender.clone(),
            Box::new(|| 1_000_000),
            Some(ledger),
        )
        .with_chain_dir(dir.clone());

        // Tip at 10 (the old chain) — the runtime snapshots the stored
        // tip's ancestry; then a payment mines at 8 (orphaned later) and
        // another at 9.
        rt.on_event(SpvEvent::Tip {
            height: 10,
            hash: old[10],
            pow_verified_through: 10,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("old tip applies");
        let tx8 = paying_tx(4_200);
        rt.on_event({
            let __x162 = tx8.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        })
        .expect("two-peer seen applies");
        rt.on_event(SpvEvent::Gone {
            txid: tx8.txid(),
            height: 8,
            block_hash: old[8],
        })
        .expect("gone books at 8");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx8.txid())
                .expect("status read"),
            Some(TxStatus::Confirmed),
            "mined at 8, tip 10: Confirmed before the reorg"
        );

        // The side follows a LONGER replacement branch: truncate the
        // stored chain below 8 (fork point 7) and store the new branch
        // 8..=14 — higher than the stored tip, different hashes above
        // the fork. No explicit Reorg event.
        let mut store = Store::open(&dir).expect("store reopens");
        assert_eq!(store.dat.tip_height(), Some(10));
        store.truncate_below(8);
        assert_eq!(store.dat.tip_height(), Some(7), "truncated to the fork");
        let new_branch = build(&mut store, old[7], 7, 1_000);
        let new_tip = *new_branch.last().expect("branch built");
        store.close().expect("new branch flushes");

        // The higher tip on the replacement branch: the ancestry walk
        // places its meeting point with the stored tip's ancestry at 7 —
        // below the stored tip 10 — and rolls the orphaned rows back.
        rt.on_event(SpvEvent::Tip {
            height: 14,
            hash: new_tip,
            pow_verified_through: 14,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("replacing tip applies");
        assert_eq!(rt.tip.height, 14, "the tip advanced");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx8.txid())
                .expect("status read"),
            Some(TxStatus::Pending),
            "the row mined in orphaned block 8 rolled back to Pending"
        );
        let row: Option<(Option<i64>, String)> = rt
            .ledger
            .as_ref()
            .expect("ledger open")
            .db()
            .conn()
            .query_row(
                "SELECT height, status FROM transactions WHERE txid = ?1",
                rusqlite::params![tx8.txid().as_bytes().to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        assert_eq!(
            row,
            Some((None, "Pending".into())),
            "the orphaned row lost its height (a Confirmed row above the fork would stay)"
        );

        // The row mined at 15 on the NEW chain survives a later plain
        // extension (15 → 17) untouched — the walk meets the stored
        // ancestry at 14, which is NOT below the stored tip 14.
        let tx15 = paying_tx(5_300);
        rt.on_event({
            let __x162 = tx15.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        })
        .expect("two-peer seen applies");
        rt.on_event(SpvEvent::Gone {
            txid: tx15.txid(),
            height: 15,
            block_hash: new_branch[1],
        })
        .expect("gone books at 15");
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx15.txid())
                .expect("status read"),
            Some(TxStatus::Confirmed),
            "mined at 15 on the new chain: Confirmed"
        );
        let ext = {
            let mut store = Store::open(&dir).expect("store reopens for the extension");
            let hs = build(&mut store, new_tip, 3, 9_000);
            store.close().expect("extension flushes");
            hs
        };
        rt.on_event(SpvEvent::Tip {
            height: 17,
            hash: *ext.last().expect("extension built"),
            pow_verified_through: 17,
            chainlocked_height: None,
            agreed: true,
        })
        .expect("extension tip applies");
        assert_eq!(rt.tip.height, 17);
        assert_eq!(
            rt.ledger
                .as_ref()
                .expect("ledger open")
                .status_of(&tx15.txid())
                .expect("status read"),
            Some(TxStatus::Confirmed),
            "an extension is not a reorg: the row at 15 stays Confirmed"
        );
    }

    // -- P6-A2g: one balance computation and one BalanceChanged per batch --

    /// One deterministic wallet-receiving tx (pays the watched p2pkh
    /// `h`): distinct `value` per tx so every `TxSummary` differs.
    fn batch_test_tx(h: [u8; 20], value: u64) -> RawTx {
        use rl_primitives::tx::TxOut;
        let mut script = vec![0x76, 0xa9, 0x14];
        script.extend_from_slice(&h);
        script.extend_from_slice(&[0x88, 0xac]);
        RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![TxOut { script, value }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        }
    }

    /// A standalone runtime on its own temp-dir wallet: the watched
    /// address row inserted, the ledger open (the same harness shape as
    /// `seen_without_row_does_not_warn`).
    fn batch_test_runtime(
        tag: &str,
        net: &Params,
    ) -> (PathBuf, SpvRuntime, broadcast::Receiver<Event>) {
        use rl_primitives::address::Address;
        let dir = std::env::temp_dir().join(format!(
            "rl-core-spv-a2g-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is post-epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let h = [9u8; 20];
        let addr = Address::p2pkh(Hash160::from_stored(h)).display(net);
        let ledger = Ledger::create(dir.join("wallet.sqlite"), *net).expect("ledger creates");
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                params![&addr],
            )
            .expect("address row inserts");
        let (sender, receiver) = broadcast::channel(64);
        let side: Arc<dyn SpvSide> = Arc::new(NullSide);
        let rt = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            sender,
            Box::new(|| 1_000_000),
            Some(ledger),
        );
        (dir, rt, receiver)
    }

    fn batch_test_events(n: usize) -> Vec<SpvEvent> {
        let h = [9u8; 20];
        (0..n)
            .map(|i| {
                let height = 100 + i as u64;
                {
                    let __x162 = batch_test_tx(h, 1_000 + i as u64);
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height,
                        block_hash: Hash256::of(&height.to_le_bytes()),
                    }
                }
            })
            .collect()
    }

    fn batch_test_drain(rx: &mut broadcast::Receiver<Event>) -> (Vec<Event>, u64) {
        let mut out = Vec::new();
        let mut lagged = 0u64;
        loop {
            match rx.try_recv() {
                Ok(ev) => out.push(ev),
                Err(broadcast::error::TryRecvError::Lagged(n)) => lagged += n,
                Err(_) => break,
            }
        }
        (out, lagged)
    }

    /// Replaces every `YYYY-MM-DDTHH:MM:SSZ` stamp (the only TEXT wall-clock
    /// value the ledger persists — `settings.updated_at`) with a fixed
    /// marker so two byte-identical restores written in different
    /// seconds compare equal. The INTEGER wall-clock columns
    /// (`transactions.time`, `first_seen`) are zeroed by the caller
    /// before the checkpoint (P6-W14).
    fn batch_test_normalize_ts(bytes: &[u8]) -> Vec<u8> {
        const MARKER: &[u8] = b"1970-01-01T00:00:00Z";
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if i + 20 <= bytes.len() && batch_test_is_iso_stamp(bytes, i) {
                out.extend_from_slice(MARKER);
                i += 20;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    fn batch_test_is_iso_stamp(b: &[u8], i: usize) -> bool {
        let d = |o: usize| (b[i + o] as char).is_ascii_digit();
        d(0) && d(1)
            && d(2)
            && d(3)
            && b[i + 4] == b'-'
            && d(5)
            && d(6)
            && b[i + 7] == b'-'
            && d(8)
            && d(9)
            && b[i + 10] == b'T'
            && d(11)
            && d(12)
            && b[i + 13] == b':'
            && d(14)
            && d(15)
            && b[i + 16] == b':'
            && d(17)
            && d(18)
            && b[i + 19] == b'Z'
    }

    /// P6-A2g (Fable 022 item 2): a scan batch computes the balances
    /// ONCE (one `BalanceChanged`) while keeping one `TxChanged` per
    /// booked tx. Two runtimes book the same scripted restore — one
    /// event-by-event (the pre-P6-A2g shape, still served by `on_event`)
    /// and one through `apply_scan_batch` — and must agree: the same
    /// multiset of `TxChanged` payloads, the batched run's single
    /// `BalanceChanged` equal to the per-event run's LAST one, and the
    /// ledger files byte-identical after the restore.
    #[test]
    fn scan_batch_one_balance_same_tx_multiset() {
        use crate::api::{Balances, TxSummary};
        const N: usize = 25;
        let net = Params::for_chain(Chain::Regtest);
        let (dir_a, mut rt_a, mut rx_a) = batch_test_runtime("per-event", &net);
        let (dir_b, mut rt_b, mut rx_b) = batch_test_runtime("batched", &net);
        let events = batch_test_events(N);

        // A: the per-event shape — one `on_event` per booked tx, each
        // with its own balance computation (the pre-P6-A2g behaviour).
        for ev in &events {
            rt_a.on_event(ev.clone()).expect("per-event apply");
        }
        // P6-W14: start B in a later wall-clock second than A, so the
        // ledger-bytes compare below always covers the stamps that differ
        // between runs (`transactions.time` / `first_seen`). Before this,
        // the test flaked only when a slow (loaded) run crossed a second.
        std::thread::sleep(std::time::Duration::from_millis(1_100));

        // B: the batched path — the applies per tx, the emissions at
        // the batch's close.
        rt_b.apply_scan_batch(&events).expect("batched apply");

        let (evs_a, lag_a) = batch_test_drain(&mut rx_a);
        let (evs_b, lag_b) = batch_test_drain(&mut rx_b);
        assert_eq!(
            lag_a, 0,
            "25 txs x 2 events fit the 64-slot channel without lag"
        );
        assert_eq!(
            lag_b, 0,
            "25 txs + 1 balance fit the 64-slot channel without lag"
        );

        let tcs = |evs: &[Event]| -> Vec<TxSummary> {
            evs.iter()
                .filter_map(|ev| match ev {
                    Event::TxChanged(s) => Some(s.clone()),
                    _ => None,
                })
                .collect()
        };
        let bcs = |evs: &[Event]| -> Vec<Balances> {
            evs.iter()
                .filter_map(|ev| match ev {
                    Event::BalanceChanged(b) => Some(*b),
                    _ => None,
                })
                .collect()
        };
        let (mut tcs_a, mut tcs_b) = (tcs(&evs_a), tcs(&evs_b));
        let (bcs_a, bcs_b) = (bcs(&evs_a), bcs(&evs_b));

        // P6-W13 (P6-A2e-R): `TxSummary.timestamp` is stamped from the
        // WALL clock (`ledger::now_secs`) — a scripted Mined carries no
        // block time — so two runs that cross a second boundary differ
        // by 1 s and the multiset compare flakes. The stamp is not the
        // value under test (the multiset is about payloads: status,
        // height, amount, label); zero it on both sides before comparing.
        for s in &mut tcs_a {
            s.timestamp = 0;
        }
        for s in &mut tcs_b {
            s.timestamp = 0;
        }

        assert_eq!(tcs_a.len(), N, "per-event run: one TxChanged per booked tx");
        assert_eq!(
            tcs_b.len(),
            N,
            "batched run: one TxChanged per booked tx (never collapsed)"
        );
        assert_eq!(
            bcs_a.len(),
            N,
            "per-event run: a balance per booked tx (the old cost)"
        );
        assert_eq!(
            bcs_b.len(),
            1,
            "batched run: exactly one balance per scan batch"
        );
        // P6-W13 (P6-A2g-R finding 1): pin the emission ORDER — the
        // batch's single BalanceChanged must sit BEFORE its first
        // TxChanged (the documented snapshot-readback invariant: each
        // TxChanged is preceded by a BalanceChanged). The multiset
        // compare below filters balances out, so without this a flush
        // emitting the balance AFTER the txs would still pass.
        let bc_pos = evs_b
            .iter()
            .position(|ev| matches!(ev, Event::BalanceChanged(_)))
            .expect("the batched run emitted its balance");
        let first_tx_pos = evs_b
            .iter()
            .position(|ev| matches!(ev, Event::TxChanged(_)))
            .expect("the batched run emitted a tx");
        assert!(
            bc_pos < first_tx_pos,
            "the batch's BalanceChanged precedes its TxChanged events"
        );
        assert!(
            !evs_b.iter().any(|ev| matches!(ev, Event::Warning(_))),
            "the batched run surfaced a warning; got {evs_b:?}"
        );
        assert_eq!(
            tcs_a, tcs_b,
            "same multiset of TxChanged (payload and delivery order)"
        );
        assert_eq!(
            bcs_b[0],
            *bcs_a
                .last()
                .expect("the per-event run emitted a final balance"),
            "the batch's BalanceChanged equals the old run's last one"
        );

        // Ledger bytes identical after the scripted restore: the
        // batched path defers only READS and EMISSIONS, so both ledgers
        // ran the same write sequence — checkpoint both and compare.
        // `settings.updated_at` carries wall-clock seconds (`strftime
        // (...,'now')`), so the raw comparison would flake across a
        // second boundary; normalize every ISO-8601 stamp first (nothing
        // else in the db has that shape — `confirmed_time` is an
        // INTEGER unix ts).
        // P6-W14: `transactions.time` and `first_seen` are INTEGER
        // wall-clock seconds (rl-wallet `now_secs` on insert; a scripted
        // Mined carries no block time), which the ISO-stamp normalizer
        // can't see. Zero them on both sides; the same UPDATE on both
        // keeps the two write sequences equal.
        const ZERO_WALL_CLOCK: &str = "UPDATE transactions SET time = 0, first_seen = 0";
        rt_a.ledger()
            .expect("runtime a keeps its ledger")
            .db()
            .conn()
            .execute(ZERO_WALL_CLOCK, [])
            .expect("a zeroes its wall-clock stamps");
        rt_b.ledger()
            .expect("runtime b keeps its ledger")
            .db()
            .conn()
            .execute(ZERO_WALL_CLOCK, [])
            .expect("b zeroes its wall-clock stamps");
        rt_a.ledger()
            .expect("runtime a keeps its ledger")
            .db()
            .checkpoint()
            .expect("a checkpoints");
        rt_b.ledger()
            .expect("runtime b keeps its ledger")
            .db()
            .checkpoint()
            .expect("b checkpoints");
        let norm = |p: &std::path::Path| {
            batch_test_normalize_ts(
                &std::fs::read(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display())),
            )
        };
        assert_eq!(
            norm(&dir_a.join("wallet.sqlite")),
            norm(&dir_b.join("wallet.sqlite")),
            "ledger bytes identical after the scripted restore"
        );
        let wal = |p: &std::path::Path| std::fs::read(p).ok().map(|v| batch_test_normalize_ts(&v));
        assert_eq!(
            wal(&dir_a.join("wallet.sqlite-wal")),
            wal(&dir_b.join("wallet.sqlite-wal")),
            "the WALs match too"
        );
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Timing evidence for the P6-A2g commit body (run release,
    /// ignored): `cargo test -p rl-core --release scan_batch_restore_timing_5000 -- --ignored --nocapture`.
    /// A warm 5,000-row wallet books a scripted restore of 5,000 scan
    /// txs — per event (the pre-P6-A2g cost: a full balance computation
    /// per booked tx, growing with the wallet) and batched (one
    /// computation per batch).
    #[test]
    #[ignore = "manual timing evidence for the P6-A2g commit body"]
    fn scan_batch_restore_timing_5000() {
        const ROWS: usize = 5_000;
        let net = Params::for_chain(Chain::Regtest);

        // The warm base: both wallets already hold `ROWS` booked rows,
        // seeded through a ledger handle on the runtime's own database
        // (closed first — the queries.rs `rt_with_ledger` shape).
        let seed = |tag: &str| -> PathBuf {
            let (dir, rt, _rx) = batch_test_runtime(tag, &net);
            drop(rt); // closes the empty ledger
            let mut ledger =
                Ledger::create(dir.join("wallet.sqlite"), net).expect("seeder reopens");
            for i in 0..ROWS {
                let height = 1_000 + i as u64;
                ledger
                    .apply(&LedgerEvent::Mined {
                        tx: batch_test_tx([9u8; 20], 1_000_000 + i as u64),
                        height,
                        block_hash: Hash256::of(&height.to_le_bytes()),
                    })
                    .expect("seed books");
            }
            dir
        };
        let dir_a = seed("timing-a");
        let dir_b = seed("timing-b");

        // The scripted restore: `ROWS` fresh scan txs over the warm base.
        let events = batch_test_events(ROWS);
        let make_rt = |dir: &PathBuf| -> (SpvRuntime, broadcast::Receiver<Event>) {
            let ledger = Ledger::create(dir.join("wallet.sqlite"), net).expect("ledger reopens");
            let (sender, receiver) = broadcast::channel(64);
            (
                SpvRuntime::new(
                    Chain::Regtest,
                    Arc::new(NullSide),
                    None,
                    sender,
                    Box::new(|| 1_000_000),
                    Some(ledger),
                ),
                receiver,
            )
        };
        let (mut rt_a, mut rx_a) = make_rt(&dir_a);
        let (mut rt_b, mut rx_b) = make_rt(&dir_b);

        let start = Instant::now();
        for ev in &events {
            rt_a.on_event(ev.clone()).expect("per-event restore");
        }
        let per_event = start.elapsed();
        let (evs_a, lag_a) = batch_test_drain(&mut rx_a);
        let n_a = evs_a.len();

        let start = Instant::now();
        rt_b.apply_scan_batch(&events).expect("batched restore");
        let batched = start.elapsed();
        let (evs_b, lag_b) = batch_test_drain(&mut rx_b);
        let n_b = evs_b.len();

        // `received + lagged == emitted` (the 64-slot channel keeps only
        // its tail for a draining-never receiver — the probe identity).
        let total_a = ROWS * 2;
        let total_b = ROWS + 1;
        assert_eq!(
            n_a + lag_a as usize,
            total_a,
            "per-event shape emits 2 x {ROWS} events (balance + summary per tx)"
        );
        assert_eq!(
            n_b + lag_b as usize,
            total_b,
            "batched shape emits {ROWS} TxChanged + 1 BalanceChanged"
        );
        eprintln!(
            "restore of {ROWS} txs on a warm {ROWS}-row ledger (release): per-event {per_event:?} ({total_a} events emitted) vs batched {batched:?} ({total_b} events emitted)"
        );
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}

/// P6-V41a (finding 057 items 1-3): the sync driver's per-batch work —
/// watch-set builds, wallet connections, compiled statements, committed
/// transactions — is O(passes), not O(batches); the cached watch set equals
/// a fresh build at every batch boundary; and a crash mid-batch resumes at
/// the last committed marker with no gap and no double-apply.
#[cfg(test)]
mod v41a_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A `0x76 0xa9 0x14 <h> 0x88 0xac` output script.
    fn p2pkh(h: &Hash160) -> Vec<u8> {
        let mut s = vec![0x76, 0xa9, 0x14];
        s.extend_from_slice(h.as_bytes());
        s.extend_from_slice(&[0x88, 0xac]);
        s
    }

    /// A tx paying `outs`, spending `ins`; `tag` keeps the txids distinct.
    fn tx(ins: &[OutPoint], outs: &[(Hash160, u64)], tag: u32) -> RawTx {
        RawTx {
            version: 2,
            tx_type: 0,
            inputs: ins
                .iter()
                .map(|op| rl_primitives::tx::TxIn {
                    prev_out: *op,
                    script_sig: Vec::new(),
                    sequence: 0xffff_ffff,
                })
                .collect(),
            outputs: outs
                .iter()
                .map(|(h, v)| rl_primitives::tx::TxOut {
                    script: p2pkh(h),
                    value: *v,
                })
                .collect(),
            nlocktime: tag,
            extra_payload: Vec::new(),
        }
    }

    type Hook = Box<dyn FnMut(u64) + Send>;

    /// The scripted scan side: every phase a no-op at `tip`; the scan
    /// streams `step`-block batches and delivers the scripted txs of each
    /// batch's range (the ledger drops what is not ours, like a bloom
    /// false positive). `hook` runs with each batch's start height before
    /// the batch is served (an import landing mid-scan).
    struct ScriptSide {
        tip: u64,
        step: u64,
        txs: BTreeMap<u64, Vec<RawTx>>,
        hook: Mutex<Option<Hook>>,
        /// P6-X15: `scan_batch` calls so far, and the call number that
        /// fails (0 = none) — a peer error between two passes.
        calls: AtomicU32,
        fail_on_call: AtomicU32,
    }

    impl ScriptSide {
        fn new(tip: u64, step: u64, txs: BTreeMap<u64, Vec<RawTx>>) -> Self {
            Self {
                tip,
                step,
                txs,
                hook: Mutex::new(None),
                calls: AtomicU32::new(0),
                fail_on_call: AtomicU32::new(0),
            }
        }
    }

    impl SpvSide for ScriptSide {
        fn headers(&self) -> Result<HeaderPhase, SpvError> {
            Ok(HeaderPhase {
                tip: self.tip,
                hash: Hash256::of(&[7u8; 32]),
                pow_verified_through: self.tip,
                forked_at: None,
                peers: 0,
                agreed: true,
            })
        }

        fn sml(&self, tip: u64) -> Result<u64, SpvError> {
            Ok(tip)
        }

        fn sporks(&self) -> Result<(), SpvError> {
            Ok(())
        }

        fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
            Ok(ClPhase {
                chainlocked_height: Some(self.tip),
                live: true,
            })
        }

        fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
            Ok(ScanPhase {
                scanned: self.tip,
                events: Vec::new(),
                withheld: Vec::new(),
            })
        }

        fn scan_batch(&self, _watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
            if let Some(hook) = self.hook.lock().expect("hook lock").as_mut() {
                hook(start);
            }
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == self.fail_on_call.load(Ordering::SeqCst) {
                return Err(SpvError::Phase {
                    phase: "scan",
                    message: format!("injected failure on batch call {call}"),
                });
            }
            let end = (start + self.step - 1).min(self.tip);
            let mut events = Vec::new();
            // A start past the tip (a resume point at the tip) scans nothing.
            for (height, txs) in self.txs.range(start..).take_while(|(h, _)| **h <= end) {
                for t in txs {
                    events.push({
                        let __x162 = t.clone();
                        SpvEvent::ScanTx {
                            txid: __x162.txid(),
                            tx: __x162,
                            height: *height,
                            block_hash: Hash256::of(&height.to_le_bytes()),
                        }
                    });
                }
            }
            Ok(ScanBatch {
                scanned: end,
                events,
                withheld: Vec::new(),
                done: end >= self.tip,
            })
        }

        fn mempool(&self) -> Result<MempoolPhase, SpvError> {
            Ok(MempoolPhase { events: Vec::new() })
        }

        fn pump(&self) -> Vec<SpvEvent> {
            Vec::new()
        }

        fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
            Ok(())
        }
    }

    /// The driver's wallet: the production `cached_watch_set` /
    /// `mark_paid_in` on a test-held `CoreRuntime`. With `check` on, every
    /// `watch()` (each batch boundary, each pass start and end) also builds
    /// the set fresh — outside the counters — and records any difference.
    struct RtWatch {
        rt: Arc<Mutex<CoreRuntime>>,
        check: bool,
        checks: Mutex<u32>,
        mismatches: Mutex<Vec<String>>,
    }

    impl RtWatch {
        fn new(rt: Arc<Mutex<CoreRuntime>>, check: bool) -> Self {
            Self {
                rt,
                check,
                checks: Mutex::new(0),
                mismatches: Mutex::new(Vec::new()),
            }
        }
    }

    impl WalletWatch for RtWatch {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            let mut rt = self.rt.lock().expect("runtime lock");
            let got = cached_watch_set(&mut rt)?;
            if self.check {
                // The check's own fresh build is not the driver's work.
                let counted = sync_counters();
                let fresh = watch_set(&rt)?;
                SYNC_COUNTERS.with(|c| c.set(counted));
                let mut n = self.checks.lock().expect("checks lock");
                *n += 1;
                if got.hash160s != fresh.hash160s || got.outpoints != fresh.outpoints {
                    self.mismatches.lock().expect("mismatch lock").push(format!(
                        "boundary {}: cached {} hashes / {} outpoints, fresh {} / {}",
                        *n,
                        got.hash160s.len(),
                        got.outpoints.len(),
                        fresh.hash160s.len(),
                        fresh.outpoints.len()
                    ));
                }
            }
            Ok(got)
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.rt
                .lock()
                .expect("runtime lock")
                .gap
                .mark_used(internal, index);
            Ok(())
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            let mut rt = self.rt.lock().expect("runtime lock");
            mark_paid_in(&mut rt, hash).map_err(|e| SpvError::Watch(e.to_string()))
        }

        fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
            let mut rt = self.rt.lock().expect("runtime lock");
            mark_paid_floored_in(&mut rt, hash, Some(floor))
                .map_err(|e| SpvError::Watch(e.to_string()))
        }
    }

    /// The fixture's `addresses` rows at external `index`.
    fn external_rows(fx: &Fixture, index: u32) -> i64 {
        fx.count(&format!(
            "SELECT COUNT(*) FROM addresses WHERE chain = 0 AND derivation_index = {index}"
        ))
    }

    /// X19-R finding 3: a mark that grows the gap window commits the
    /// growth floor with its address row. Nothing runs after the mark
    /// returns (as if the process stopped there): a fresh connection reads
    /// both. The floor takes the lower value; a mark inside the window
    /// stores none.
    #[test]
    fn x19r_growing_mark_commits_the_floor_with_its_row() {
        let fx = Fixture::new("x19r-mark-floor");
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert_eq!(external_rows(&fx, 45), 0);
        assert_eq!(growth_floor_key(&fx), None);

        let stored = watch
            .mark_paid_floored(&fx.hash(false, 45), 100)
            .expect("the mark");
        let (rows, floor) = (external_rows(&fx, 45), growth_floor_key(&fx));
        eprintln!("X19R mark 45: stored {stored} rows {rows} floor {floor:?}");
        assert!(stored, "the growing mark stored the floor");
        assert_eq!(rows, 1, "the row is committed");
        assert_eq!(floor, Some(100), "the floor is committed with it");
        assert!(
            fx.rt
                .lock()
                .expect("runtime lock")
                .db
                .as_ref()
                .expect("wallet db")
                .conn()
                .is_autocommit(),
            "no transaction is left open"
        );

        // Another growing mark: the lower floor wins, a higher one does not
        // raise it.
        assert!(
            watch
                .mark_paid_floored(&fx.hash(false, 46), 80)
                .expect("mark")
        );
        assert_eq!(growth_floor_key(&fx), Some(80));
        assert!(
            watch
                .mark_paid_floored(&fx.hash(false, 47), 120)
                .expect("mark")
        );
        assert_eq!(growth_floor_key(&fx), Some(80));

        // Inside the window (below the last used index): no growth.
        fx.db()
            .settings_set("scan_growth_floor", "")
            .expect("floor clears");
        assert!(
            !watch
                .mark_paid_floored(&fx.hash(false, 10), 5)
                .expect("mark")
        );
        assert_eq!(external_rows(&fx, 10), 1, "the row is stored");
        assert_eq!(growth_floor_key(&fx), None, "no floor without growth");
    }

    /// X19-R finding 3: the floor's write fails after the address row is
    /// inserted. The one transaction rolls both back: on disk (the window a
    /// restart sees) nothing grew. The in-memory window keeps the mark —
    /// the runtime floors that itself (`mark_payees`) — and a retry still
    /// finds the row missing, grows the stored window and floors it.
    #[test]
    fn x19r_failed_floor_write_rolls_back_the_growing_mark() {
        let fx = Fixture::new("x19r-mark-rollback");
        let watch = RtWatch::new(fx.rt.clone(), false);
        let narrow = watch.watch().expect("watch").hash160s.len();
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER nofloor BEFORE INSERT ON settings
                 WHEN NEW.key = 'scan_growth_floor'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger installs");
        let r = watch.mark_paid_floored(&fx.hash(false, 45), 100);
        let (rows, floor) = (external_rows(&fx, 45), growth_floor_key(&fx));
        let after = watch.watch().expect("watch").hash160s.len();
        eprintln!("X19R failed mark: {r:?} rows {rows} floor {floor:?} watch {narrow} -> {after}");
        assert!(r.is_err(), "the mark fails");
        assert_eq!(rows, 0, "the row went with the failed transaction");
        assert_eq!(floor, None, "the floor went with it");
        assert!(after > narrow, "the in-memory window keeps the mark");
        assert!(
            fx.rt
                .lock()
                .expect("runtime lock")
                .db
                .as_ref()
                .expect("wallet db")
                .conn()
                .is_autocommit(),
            "no transaction is left open"
        );

        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER nofloor;")
            .expect("trigger drops");
        assert!(
            watch
                .mark_paid_floored(&fx.hash(false, 45), 100)
                .expect("retry")
        );
        assert_eq!(external_rows(&fx, 45), 1);
        assert_eq!(growth_floor_key(&fx), Some(100));
        assert!(watch.watch().expect("watch").hash160s.len() > narrow);
    }

    /// A created wallet db (no `scan_from`: the scan starts at 1) and the
    /// Core runtime on it, watching seed 0's account-0 xpub.
    struct Fixture {
        dir: PathBuf,
        path: PathBuf,
        rt: Arc<Mutex<CoreRuntime>>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "p6v41a-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let wallets_dir = dir.join("wallets");
            std::fs::create_dir_all(&wallets_dir).expect("test dir");
            let path = wallets_dir.join("w.sqlite");
            drop(Ledger::create(&path, Params::REGTEST).expect("ledger creates"));
            let cfg = crate::api::CoreConfig {
                data_dir: dir.clone(),
                network: Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: Vec::new(),
                paranoid: false,
            };
            let db = WalletDb::open(&path).expect("wallet db opens");
            let mut rt = CoreRuntime::new(
                cfg,
                Params::REGTEST,
                dir.clone(),
                wallets_dir,
                Some(db),
                Some("w".to_owned()),
                Arc::new(EventBus::new(64)),
            )
            .expect("runtime assembles");
            let kc = rl_wallet::keys::Keychain::from_seed(&[0u8; 64], &Params::REGTEST)
                .expect("keychain");
            let wo = rl_wallet::keys::WatchOnly::from_xpub(
                &kc.xpub_for_account(0).expect("xpub").to_string(),
                0,
                &Params::REGTEST,
            )
            .expect("xpub imports");
            for internal in [false, true] {
                wo.extend_window(internal, 50).expect("index extends");
            }
            rt.watch_only = Some(wo);
            Self {
                dir,
                path,
                rt: Arc::new(Mutex::new(rt)),
            }
        }

        /// The derived hash at `{chain}/{index}` (index < 50).
        fn hash(&self, internal: bool, index: usize) -> Hash160 {
            let rt = self.rt.lock().expect("runtime lock");
            rt.watch_only
                .as_ref()
                .expect("watch-only xpub")
                .window_hashes(internal)[index]
        }

        /// P6-X15: the derived external hash at any `index` — from a
        /// separate watch-only copy of the same xpub, so the runtime's own
        /// window (and so its watch set) stays where the gap policy has it.
        fn hash_beyond(&self, index: u32) -> Hash160 {
            let kc = rl_wallet::keys::Keychain::from_seed(&[0u8; 64], &Params::REGTEST)
                .expect("keychain");
            let wo = rl_wallet::keys::WatchOnly::from_xpub(
                &kc.xpub_for_account(0).expect("xpub").to_string(),
                0,
                &Params::REGTEST,
            )
            .expect("xpub imports");
            wo.extend_window(false, index + 1).expect("index extends");
            wo.window_hashes(false)[index as usize]
        }

        /// A sync runtime on the fixture's wallet: its own ledger
        /// connection, the same file as the resume marker's db.
        fn spv(&self, side: Arc<dyn SpvSide>) -> SpvRuntime {
            let (tx, _rx) = broadcast::channel::<Event>(1024);
            let ledger = Ledger::open(&self.path, Params::REGTEST).expect("ledger opens");
            SpvRuntime::new(
                Chain::Regtest,
                side,
                None,
                tx,
                Box::new(|| 1_000_000),
                Some(ledger),
            )
            .with_wallet_db(Some(self.path.clone()))
        }

        fn db(&self) -> WalletDb {
            WalletDb::open(&self.path).expect("wallet db opens")
        }

        fn scanned_height(&self) -> Option<u64> {
            self.db()
                .settings_get("scanned_height")
                .expect("settings read")
                .and_then(|s| s.parse().ok())
        }

        fn count(&self, sql: &str) -> i64 {
            self.db()
                .conn()
                .query_row(sql, [], |r| r.get(0))
                .expect("count query")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The guard (finding 057 items 1-3): 20,000 empty blocks in 200
    /// batches. Pre-V41a every batch rebuilt the watch set (a `Ledger`
    /// open + three statements) and opened the wallet db again for its
    /// resume marker — ~200 builds, ~400 opens, ~800 statements. Now the
    /// set is rebuilt only when a key part moves, the marker rides the
    /// ledger's long-lived connection with cached statements, and each
    /// batch is one transaction.
    #[test]
    fn p6_v41a_guard_empty_scan_work_is_per_pass_not_per_batch() {
        let fx = Fixture::new("guard");
        let side: Arc<dyn SpvSide> = Arc::new(ScriptSide::new(20_000, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side);
        reset_sync_counters();
        spv.startup(&watch).expect("the startup sequence completes");
        let c = sync_counters();
        eprintln!("P6-V41a guard, 20,000 empty blocks: {c:?}");
        assert_eq!(c.batches, 200, "200 batches of 100 blocks");
        assert_eq!(c.passes, 1, "nothing paid: one pass");
        assert_eq!(
            fx.scanned_height(),
            Some(20_000),
            "the marker reached the tip"
        );
        assert!(
            c.watch_builds <= 2 * c.passes,
            "watch-set builds are per pass, not per batch: {c:?}"
        );
        assert!(
            c.db_opens <= c.passes,
            "no wallet connection per batch: {c:?}"
        );
        assert!(
            c.stmts_prepared <= 12,
            "statements compile once per connection, not per batch: {c:?}"
        );
        // One per batch (its marker included), plus the per-pass and
        // per-session writes: a growth pass's rollback, the final marker,
        // the catch-up tail key.
        assert!(
            c.txs_committed <= c.batches + 2 * c.passes + 2,
            "one transaction per batch (its marker included): {c:?}"
        );
    }

    /// Must-not-change 1: the filter's contents at every batch boundary.
    /// A run that grows the gap window (a payment to external 45 → a
    /// second pass), imports a key mid-scan (an imported `addresses` row
    /// and a coin to it) and spends the first coin (change to internal 0):
    /// at every `watch()` the cached set equals a fresh build. Also: one
    /// transaction per batch while the run books txs (pre-V41a: one per
    /// ledger event plus one per marker).
    #[test]
    fn p6_v41a_cached_watch_equals_fresh_at_every_boundary() {
        let fx = Fixture::new("boundary");
        let ext45 = fx.hash(false, 45);
        let int0 = fx.hash(true, 0);
        let imported = Hash160::of(&[5u8; 20]);
        let elsewhere = Hash160::of(&[4u8; 20]);
        let pay = tx(&[], &[(ext45, 500_000)], 1);
        let to_import = tx(&[], &[(imported, 70_000)], 2);
        let spend = tx(
            &[OutPoint {
                txid: pay.txid(),
                vout: 0,
            }],
            &[(int0, 300_000), (elsewhere, 199_000)],
            3,
        );
        let mut txs = BTreeMap::new();
        txs.insert(150, vec![pay]);
        txs.insert(470, vec![to_import]);
        txs.insert(650, vec![spend]);
        let side = Arc::new(ScriptSide::new(1_000, 100, txs));
        let rt = fx.rt.clone();
        let addr = rl_primitives::address::Address::p2pkh(imported).display(&Params::REGTEST);
        *side.hook.lock().expect("hook lock") = Some(Box::new(move |start| {
            if start == 401 {
                let rt = rt.lock().expect("runtime lock");
                let db = rt.db.as_ref().expect("wallet db");
                db.conn()
                    .execute(
                        "INSERT OR IGNORE INTO addresses (account, chain, derivation_index, address)
                         VALUES (?1, 0, 0, ?2)",
                        params![IMPORTED_ACCOUNT as i64, addr],
                    )
                    .expect("imported row inserts");
            }
        }));
        let watch = RtWatch::new(fx.rt.clone(), true);
        let side: Arc<dyn SpvSide> = side;
        let mut spv = fx.spv(side);
        reset_sync_counters();
        spv.startup(&watch).expect("the startup sequence completes");
        let c = sync_counters();
        eprintln!("P6-V41a boundary run: {c:?}");
        let mismatches = watch.mismatches.lock().expect("mismatch lock").clone();
        let checks = *watch.checks.lock().expect("checks lock");
        assert!(mismatches.is_empty(), "cached != fresh: {mismatches:?}");
        assert!(
            u64::from(checks) >= c.batches,
            "every batch boundary was checked ({checks} checks, {} batches)",
            c.batches
        );
        assert_eq!(
            c.passes, 2,
            "the payment to external 45 grew the window once"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 3);
        assert_eq!(
            fx.count("SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL"),
            370_000,
            "change + the imported coin are unspent"
        );
        assert_eq!(fx.scanned_height(), Some(1_000));
        assert!(
            c.txs_committed <= c.batches + 2 * c.passes + 2,
            "one transaction per batch while booking (plus the per-pass and \
             per-session writes): {c:?}"
        );
    }

    /// Must-not-change 2: the resume semantics. Batches 1-100 / 101-200 /
    /// 201-300; txs at 50, 150 and 160; the booking of the tx at 160 fails
    /// (a trigger — `RAISE(ROLLBACK)` kills the whole open transaction,
    /// `RAISE(ABORT)` only the statement). The run stops with the marker at
    /// the last committed batch (100); the restart books every tx exactly
    /// once and reaches the tip.
    /// P6-X83 fix round 1 (review C1): a round that panics inside a scan
    /// batch (its transaction open, `scan_batch` set, a tx booked inside
    /// it) goes back with the batch rolled back and closed. Red before the
    /// fix: the put-back runtime kept the open `BEGIN IMMEDIATE`, so the
    /// write lock stayed held, a later own send's record landed inside the
    /// uncommitted transaction (lost on exit), and `announce_own` queued it
    /// in the dead batch instead of emitting.
    #[test]
    fn x83_a_panic_inside_a_scan_batch_rolls_it_back_before_the_put_back() {
        let fx = Fixture::new("x83-panic-batch");
        let booked = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let own = tx(&[], &[(fx.hash(false, 1), 200_000)], 2);
        let row = |t: &RawTx| {
            let hex: String = t
                .txid()
                .as_bytes()
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect();
            fx.count(&format!(
                "SELECT COUNT(*) FROM transactions WHERE txid = X'{hex}'"
            ))
        };
        let side: Arc<dyn SpvSide> = Arc::new(ScriptSide::new(0, 100, BTreeMap::new()));
        // As the scan pass does before it opens a batch: the paid address
        // row first (committed on the Core runtime's connection).
        let wallet = RtWatch::new(fx.rt.clone(), false);
        wallet
            .mark_paid(&fx.hash(false, 0))
            .expect("the paid row writes");
        let watch = wallet.watch().expect("the watch set builds");
        // Read inside the round; asserted after it (a failed assert inside
        // would only be one more caught panic).
        let opened = std::sync::atomic::AtomicBool::new(false);
        let booked_in_batch = std::sync::atomic::AtomicBool::new(false);
        let held: Mutex<Option<SpvRuntime>> = Mutex::new(None);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_checked_out_with(
                fx.spv(side),
                |s| {
                    s.set_watch(watch);
                    // Where `apply_scan_batch_with_marker` is between two
                    // events: the transaction open, one tx booked in it.
                    s.begin_batch_tx();
                    s.scan_batch = Some(Vec::new());
                    opened.store(s.batch_tx_open, Ordering::SeqCst);
                    let applied = s.on_event({
                        let __x162 = booked.clone();
                        SpvEvent::ScanTx {
                            txid: __x162.txid(),
                            tx: __x162,
                            height: 1,
                            block_hash: Hash256::of(&1u64.to_le_bytes()),
                        }
                    });
                    booked_in_batch.store(
                        applied.is_ok() && s.has_tx_row(&booked.txid()),
                        Ordering::SeqCst,
                    );
                    panic!("injected: a panic mid-batch");
                },
                |s| *held.lock().expect("held lock") = Some(s),
            )
        }));
        assert!(unwound.is_err(), "the panic goes on unwinding");
        assert!(
            opened.load(Ordering::SeqCst),
            "the batch transaction opened"
        );
        assert!(
            booked_in_batch.load(Ordering::SeqCst),
            "the scanned tx was booked inside the batch"
        );
        let mut spv = held
            .lock()
            .expect("held lock")
            .take()
            .expect("the runtime was put back");
        assert!(!spv.batch_tx_open, "the batch transaction is closed");
        assert!(spv.scan_batch.is_none(), "no dead batch defers emissions");
        assert!(
            spv.ledger
                .as_ref()
                .expect("ledger")
                .db()
                .conn()
                .is_autocommit(),
            "no transaction is left open on the ledger's connection"
        );
        assert_eq!(
            row(&booked),
            0,
            "the half batch rolled back; the next scan re-covers it"
        );
        fx.db()
            .conn()
            .execute_batch("BEGIN IMMEDIATE; COMMIT;")
            .expect("the write lock is free for another connection");
        assert!(spv.record_own(&own).expect("record_own"), "a new record");
        assert_eq!(row(&own), 1, "a later own send's record is durable at once");
    }

    #[test]
    fn p6_v41a_crash_mid_batch_resumes_at_last_committed_marker() {
        for mode in ["ROLLBACK", "ABORT"] {
            let fx = Fixture::new(&format!("resume-{mode}"));
            let a = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
            let b = tx(&[], &[(fx.hash(false, 1), 200_000)], 2);
            let c = tx(&[], &[(fx.hash(false, 2), 300_000)], 3);
            let hex: String = c
                .txid()
                .as_bytes()
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect();
            let mut txs = BTreeMap::new();
            txs.insert(50, vec![a]);
            txs.insert(150, vec![b]);
            txs.insert(160, vec![c]);
            let side: Arc<dyn SpvSide> = Arc::new(ScriptSide::new(300, 100, txs));
            fx.db()
                .conn()
                .execute_batch(&format!(
                    "CREATE TRIGGER boom BEFORE INSERT ON transactions
                     WHEN NEW.txid = X'{hex}'
                     BEGIN SELECT RAISE({mode}, 'injected'); END;"
                ))
                .expect("trigger installs");
            let watch = RtWatch::new(fx.rt.clone(), false);
            {
                let mut spv = fx.spv(side.clone());
                assert!(
                    spv.startup(&watch).is_err(),
                    "{mode}: the failed booking stops the scan"
                );
            }
            assert_eq!(
                fx.scanned_height(),
                Some(100),
                "{mode}: the marker stays at the last committed batch"
            );
            fx.db()
                .conn()
                .execute_batch("DROP TRIGGER boom;")
                .expect("trigger drops");
            // The restart: a fresh sync runtime (its own connection) on the
            // same files.
            let mut spv = fx.spv(side);
            spv.startup(&watch).expect("the restart completes");
            assert_eq!(
                fx.scanned_height(),
                Some(300),
                "{mode}: the restart reaches the tip"
            );
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                3,
                "{mode}: no gap — every tx is booked"
            );
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM utxos"),
                3,
                "{mode}: no double-apply"
            );
            assert_eq!(
                fx.count(
                    "SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL"
                ),
                600_000,
                "{mode}: the balance is the three coins once"
            );
        }
    }

    // ---- P6-X03 (finding 213): the steady-state scan ----

    /// A steady-state side shaped like the live one: `pump_round` reads the
    /// persisted `scanned_height` and delivers ONE scan batch covering
    /// `(scanned_height, tip]` with its resume point. It never writes the
    /// marker. `reorg` is a fork it reports once, in step 1.
    struct PumpSide {
        db: PathBuf,
        tip: AtomicU64,
        /// X19-R: behind a lock so a test can put a new branch's tx in.
        txs: Mutex<BTreeMap<u64, Vec<RawTx>>>,
        reorg: Mutex<Option<u64>>,
        rounds: AtomicU32,
        /// P6-X15: how many of the next `scan` calls (the growth pass's
        /// batches go through it) fail — a peer error mid-rescan.
        fail_scans: AtomicU32,
        /// P6-X19: with a `step`, `scan_batch` streams `step`-block
        /// batches, and batch call number `fail_on_batch` (counted in
        /// `batch_calls`, 0 = none) fails.
        step: u64,
        batch_calls: AtomicU32,
        fail_on_batch: AtomicU32,
        /// P6-X19: the header store's base — `covers` refuses below it.
        store_base: AtomicU64,
        tail: Mutex<Vec<SpvEvent>>,
        /// X19-R: the next `extend_watch` fails (once).
        fail_extend: AtomicBool,
        /// P6-X27: step 2 failed before its first batch (no scan batches).
        no_scan: AtomicBool,
        /// P6-X50: every `extend_watch` the side accepted — the number of
        /// `pump_round` calls before it, and the set.
        extends: Mutex<Vec<(u32, WatchSet)>>,
        /// P6-X52a: the header store's last record — `covers` is false
        /// above it too, as `LiveNet::covers` is (`u64::MAX`: no limit).
        store_tip: AtomicU64,
        /// P6-X52a: step 1's events after the `reorg` (a head `Tip`).
        head: Mutex<Vec<SpvEvent>>,
        /// P6-X52a: the next round's header pass extends the store down
        /// to genesis before its scan step, as the live side's does.
        extend_in_round: AtomicBool,
    }

    impl PumpSide {
        fn new(db: &Path, tip: u64, txs: BTreeMap<u64, Vec<RawTx>>) -> Self {
            Self {
                db: db.to_path_buf(),
                tip: AtomicU64::new(tip),
                txs: Mutex::new(txs),
                reorg: Mutex::new(None),
                rounds: AtomicU32::new(0),
                fail_scans: AtomicU32::new(0),
                step: 0,
                batch_calls: AtomicU32::new(0),
                fail_on_batch: AtomicU32::new(0),
                store_base: AtomicU64::new(0),
                tail: Mutex::new(Vec::new()),
                fail_extend: AtomicBool::new(false),
                no_scan: AtomicBool::new(false),
                extends: Mutex::new(Vec::new()),
                store_tip: AtomicU64::new(u64::MAX),
                head: Mutex::new(Vec::new()),
                extend_in_round: AtomicBool::new(false),
            }
        }

        fn events_from(&self, start: u64) -> Vec<SpvEvent> {
            let tip = self.tip.load(Ordering::SeqCst);
            let mut events = Vec::new();
            if start > tip {
                return events;
            }
            for (height, txs) in self.txs.lock().expect("txs lock").range(start..=tip) {
                for t in txs {
                    events.push({
                        let __x162 = t.clone();
                        SpvEvent::ScanTx {
                            txid: __x162.txid(),
                            tx: __x162,
                            height: *height,
                            block_hash: Hash256::of(&height.to_le_bytes()),
                        }
                    });
                }
            }
            events
        }
    }

    impl SpvSide for PumpSide {
        fn headers(&self) -> Result<HeaderPhase, SpvError> {
            let tip = self.tip.load(Ordering::SeqCst);
            Ok(HeaderPhase {
                tip,
                hash: Hash256::of(&[7u8; 32]),
                pow_verified_through: tip,
                forked_at: None,
                peers: 0,
                agreed: true,
            })
        }

        fn sml(&self, tip: u64) -> Result<u64, SpvError> {
            Ok(tip)
        }

        fn sporks(&self) -> Result<(), SpvError> {
            Ok(())
        }

        fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
            Ok(ClPhase {
                chainlocked_height: Some(tip),
                live: true,
            })
        }

        fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
            if self
                .fail_scans
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(SpvError::Phase {
                    phase: "scan",
                    message: "injected failure".into(),
                });
            }
            Ok(ScanPhase {
                scanned: self.tip.load(Ordering::SeqCst),
                events: self.events_from(start),
                withheld: Vec::new(),
            })
        }

        fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
            let tip = self.tip.load(Ordering::SeqCst);
            if self.step == 0 {
                let ph = self.scan(watch, start)?;
                return Ok(ScanBatch {
                    scanned: ph.scanned,
                    events: ph.events,
                    withheld: ph.withheld,
                    done: true,
                });
            }
            let call = self.batch_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == self.fail_on_batch.load(Ordering::SeqCst) {
                return Err(SpvError::Phase {
                    phase: "scan",
                    message: format!("injected failure on batch call {call}"),
                });
            }
            let end = (start + self.step - 1).min(tip);
            let mut events = self.events_from(start);
            events.retain(|ev| matches!(ev, SpvEvent::ScanTx { height, .. } if *height <= end));
            Ok(ScanBatch {
                scanned: end,
                events,
                withheld: Vec::new(),
                done: end >= tip,
            })
        }

        fn covers(&self, height: u64) -> bool {
            height >= self.store_base.load(Ordering::SeqCst)
                && height <= self.store_tip.load(Ordering::SeqCst)
        }

        fn mempool(&self) -> Result<MempoolPhase, SpvError> {
            Ok(MempoolPhase { events: Vec::new() })
        }

        fn pump(&self) -> Vec<SpvEvent> {
            Vec::new()
        }

        fn pump_round(&self) -> PumpRound {
            self.rounds.fetch_add(1, Ordering::SeqCst);
            if self.extend_in_round.swap(false, Ordering::SeqCst) {
                self.store_base.store(0, Ordering::SeqCst);
            }
            let mut head: Vec<SpvEvent> = self
                .reorg
                .lock()
                .expect("reorg lock")
                .take()
                .map(|fork_height| SpvEvent::Reorg { fork_height })
                .into_iter()
                .collect();
            head.append(&mut self.head.lock().expect("head lock"));
            // P6-X52a: no resume point (a wallet the runtime has not
            // adopted yet) means no scan step, as on the live side.
            let scanned = WalletDb::open(&self.db)
                .expect("wallet db opens")
                .settings_get("scanned_height")
                .expect("settings read")
                .and_then(|s| s.parse::<u64>().ok());
            let scan = match scanned {
                Some(scanned) if !self.no_scan.load(Ordering::SeqCst) => vec![PumpScanBatch {
                    events: self.events_from(scanned + 1),
                    resume: self.tip.load(Ordering::SeqCst),
                    scanned: self.tip.load(Ordering::SeqCst),
                    withheld: Vec::new(),
                }],
                _ => Vec::new(),
            };
            PumpRound {
                head,
                scan,
                tail: std::mem::take(&mut *self.tail.lock().expect("tail lock")),
                mempool_skipped: false,
            }
        }

        fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
            if self.fail_extend.swap(false, Ordering::SeqCst) {
                return Err(SpvError::Phase {
                    phase: "extend_watch",
                    message: "injected failure".into(),
                });
            }
            self.extends
                .lock()
                .expect("extends lock")
                .push((self.rounds.load(Ordering::SeqCst), watch.clone()));
            Ok(())
        }
    }

    fn txid_hex(t: &RawTx) -> String {
        t.txid()
            .as_bytes()
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    }

    /// A booking error in the steady round (a trigger on the paying tx's
    /// row; `ROLLBACK` kills the whole batch transaction, `ABORT` the
    /// statement): the round fails, the marker stays at the old height, and
    /// the next round — the SAME runtime and ledger connection — books the
    /// payment once and moves the marker. Before P6-X03 the marker was on
    /// disk before the booking was tried.
    #[test]
    fn p6_x03_booking_error_keeps_the_marker_and_the_next_round_books() {
        for mode in ["ROLLBACK", "ABORT"] {
            let fx = Fixture::new(&format!("x03-book-{mode}"));
            let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
            let mut txs = BTreeMap::new();
            txs.insert(103, vec![pay.clone()]);
            let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
            let watch = RtWatch::new(fx.rt.clone(), false);
            let mut spv = fx.spv(side.clone());
            spv.startup(&watch).expect("the startup completes");
            assert_eq!(fx.scanned_height(), Some(100));

            // A new block pays the wallet; its booking fails.
            side.tip.store(105, Ordering::SeqCst);
            fx.db()
                .conn()
                .execute_batch(&format!(
                    "CREATE TRIGGER boom BEFORE INSERT ON transactions
                     WHEN NEW.txid = X'{}'
                     BEGIN SELECT RAISE({mode}, 'injected'); END;",
                    txid_hex(&pay)
                ))
                .expect("trigger installs");
            assert!(spv.pump(&watch).is_err(), "{mode}: the round fails");
            assert_eq!(
                fx.scanned_height(),
                Some(100),
                "{mode}: the marker did not pass the unbooked payment"
            );
            assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);

            fx.db()
                .conn()
                .execute_batch("DROP TRIGGER boom;")
                .expect("trigger drops");
            spv.pump(&watch).expect("the next round completes");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                1,
                "{mode}: the next round booked the payment"
            );
            assert_eq!(
                fx.count(
                    "SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL"
                ),
                100_000,
                "{mode}: once"
            );
            assert_eq!(fx.scanned_height(), Some(105), "{mode}: the marker moved");
        }
    }

    /// A fault between the booking and the marker (a trigger on the marker
    /// write). `ABORT`: the payment is stored, the marker is not — behind,
    /// never ahead. `ROLLBACK`: neither is stored and the round fails. In
    /// both the next round re-covers the block and ends with the payment
    /// booked once and the marker at the tip.
    #[test]
    fn p6_x03_marker_fault_never_leaves_the_marker_ahead_of_the_bookings() {
        for mode in ["ROLLBACK", "ABORT"] {
            let fx = Fixture::new(&format!("x03-marker-{mode}"));
            let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
            let mut txs = BTreeMap::new();
            txs.insert(103, vec![pay]);
            let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
            let watch = RtWatch::new(fx.rt.clone(), false);
            let mut spv = fx.spv(side.clone());
            spv.startup(&watch).expect("the startup completes");
            side.tip.store(105, Ordering::SeqCst);
            fx.db()
                .conn()
                .execute_batch(&format!(
                    "CREATE TRIGGER boom BEFORE INSERT ON settings
                     WHEN NEW.key = 'scanned_height' AND NEW.value = '105'
                     BEGIN SELECT RAISE({mode}, 'injected'); END;"
                ))
                .expect("trigger installs");
            let res = spv.pump(&watch);
            assert_eq!(
                fx.scanned_height(),
                Some(100),
                "{mode}: the marker stayed at the old height"
            );
            let booked = fx.count("SELECT COUNT(*) FROM transactions");
            if mode == "ROLLBACK" {
                assert!(res.is_err(), "the batch was not stored: the round fails");
                assert_eq!(booked, 0, "nothing of the batch is stored");
            } else {
                assert_eq!(
                    booked, 1,
                    "the payment is stored; only the marker is behind"
                );
            }

            fx.db()
                .conn()
                .execute_batch("DROP TRIGGER boom;")
                .expect("trigger drops");
            spv.pump(&watch).expect("the next round completes");
            assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM utxos"),
                1,
                "{mode}: no double-apply"
            );
            assert_eq!(fx.scanned_height(), Some(105));
        }
    }

    /// A fork rewind that cannot be written stops the round with a typed
    /// error; no marker moves forward and nothing is scanned until the
    /// rewind is on disk. Then the round re-scans from the fork and books
    /// the new branch's payment. Before P6-X03 the failed rewind was only
    /// logged: the round went on with the marker above the fork.
    #[test]
    fn p6_x03_failed_fork_rewind_stops_the_round() {
        let fx = Fixture::new("x03-rewind");
        // The new branch pays the wallet at 95 — below the old marker (100).
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(95, vec![pay]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        {
            let mut spv = fx.spv(side);
            spv.startup(&watch).expect("the startup completes");
        }
        assert_eq!(fx.scanned_height(), Some(100));
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the restart completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);

        side.tip.store(105, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(90);
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER norewind BEFORE INSERT ON settings
                 WHEN NEW.key = 'scanned_height' AND CAST(NEW.value AS INTEGER) < 100
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger installs");
        let err = spv
            .pump(&watch)
            .expect_err("the failed rewind stops the round");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(
            fx.scanned_height(),
            Some(100),
            "no marker moved forward past the fork's range"
        );
        // While the rewind cannot be written, a round does not even scan.
        let asked = side.rounds.load(Ordering::SeqCst);
        let err = spv.pump(&watch).expect_err("still stopped");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(
            side.rounds.load(Ordering::SeqCst),
            asked,
            "the side was not asked"
        );
        assert_eq!(fx.scanned_height(), Some(100));

        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER norewind;")
            .expect("trigger drops");
        spv.pump(&watch)
            .expect("the round completes once the rewind is stored");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the fork's range was re-scanned: the branch payment is booked"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM utxos"), 1);
        assert_eq!(fx.scanned_height(), Some(105));
    }

    // ---- P6-X15 (X03-R follow-ups): the quiet round, the growth rollback ----

    /// A round with nothing to book still moves the marker: tip 100 -> 105,
    /// no payment, one pump -> the stored resume point is 105. A marker that
    /// moved only with events would leave every quiet stretch to be scanned
    /// again by the next round.
    #[test]
    fn p6_x15_quiet_round_moves_the_marker() {
        let fx = Fixture::new("x15-quiet");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        side.tip.store(105, Ordering::SeqCst);
        spv.pump(&watch).expect("the quiet round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            0,
            "nothing to book"
        );
        assert_eq!(
            fx.scanned_height(),
            Some(105),
            "the quiet round moved the marker to the tip"
        );
    }

    /// The marker trigger both growth tests use: any `scanned_height`
    /// write below `floor` fails (the rollback), the forward marker passes.
    fn block_rollback(fx: &Fixture, floor: u64) {
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER norollback BEFORE INSERT ON settings
                 WHEN NEW.key = 'scanned_height' AND CAST(NEW.value AS INTEGER) < {floor}
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ))
            .expect("trigger installs");
    }

    fn unblock_rollback(fx: &Fixture) {
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER norollback;")
            .expect("trigger drops");
    }

    /// The steady round's growth (X03-R, Low, older than X03), as P6-X69
    /// left it. A payment to external 45 grows the gap window; the grown
    /// window also covers a payment to external 60 in the same blocks,
    /// which only a scan with the grown set books. P6-X15 rolled the marker
    /// back to the round's floor for that and stopped the round when the
    /// rollback could not be written. P6-X69: there is no rollback. The
    /// marker stays at the tip, the round's floor is stored and the
    /// re-check covers the range. Shown with every backward marker write
    /// blocked for the whole test: the re-check is cut by a peer error,
    /// the next round finishes it, and the marker never moves back.
    #[test]
    fn p6_x69_pump_growth_needs_no_marker_rollback() {
        let fx = Fixture::new("x15-pump-grow");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(103, vec![near]);
        txs.insert(104, vec![far]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        side.tip.store(105, Ordering::SeqCst);
        side.fail_scans.store(1, Ordering::SeqCst);
        block_rollback(&fx, 105);
        assert!(
            spv.pump(&watch).is_err(),
            "the round returns the cut re-check's error"
        );
        assert_eq!(spv.pending_rewind, None, "no rollback was asked for");
        assert_eq!(
            fx.scanned_height(),
            Some(105),
            "the marker stays at the tip"
        );
        assert_eq!(
            growth_floor_key(&fx),
            Some(100),
            "the round's floor is stored: the range is owed its re-check"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        side.fail_scans.store(0, Ordering::SeqCst);

        // The next round's re-check, with the backward writes still blocked.
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the re-check booked the payment to external 60"
        );
        assert_eq!(
            fx.count("SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL"),
            300_000,
            "both coins, once"
        );
        assert_eq!(fx.scanned_height(), Some(105));
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
        unblock_rollback(&fx);
    }

    /// The startup scan's growth, the same: the ONE pass books the payment
    /// to external 45 (the window grows) and ends at the tip; the re-check
    /// that follows is cut by a peer error. Before P6-X69 the marker went
    /// back to the range's start for a second full pass (and P6-X15 stopped
    /// the startup when that rollback could not be written). Now no
    /// backward write is asked for at all (they are blocked for the whole
    /// test): the retry runs the re-check only, and books the payment to
    /// external 60.
    #[test]
    fn p6_x69_startup_growth_needs_no_marker_rollback() {
        let fx = Fixture::new("x15-start-grow");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![near]);
        txs.insert(60, vec![far]);
        let side = Arc::new(ScriptSide::new(100, 100, txs));
        side.fail_on_call.store(2, Ordering::SeqCst);
        block_rollback(&fx, 100);
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        assert!(spv.startup(&watch).is_err(), "the re-check is cut");
        assert_eq!(spv.pending_rewind, None, "no rollback was asked for");
        assert_eq!(
            fx.scanned_height(),
            Some(100),
            "the one pass keeps its marker"
        );
        assert_eq!(growth_floor_key(&fx), Some(0), "the pass's floor is stored");
        side.fail_on_call.store(0, Ordering::SeqCst);

        let starts: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let starts = starts.clone();
            *side.hook.lock().expect("hook lock") = Some(Box::new(move |start| {
                starts.lock().expect("starts lock").push(start);
            }));
        }
        spv.startup(&watch).expect("the retry completes");
        assert_eq!(
            *starts.lock().expect("starts lock"),
            vec![1, 1, 101],
            "the re-check (its pass, and one more for the coin it booked),              then the scan asks only for blocks above the marker"
        );
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the re-check booked the payment to external 60"
        );
        assert_eq!(
            fx.count("SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL"),
            300_000,
            "both coins, once"
        );
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), None);
        unblock_rollback(&fx);
    }

    /// X19-R repro: the window grows through a TAIL (mempool) payee, the
    /// round is cut before the growth block's rollback.
    #[test]
    fn x19r_tail_payee_growth_cut_before_the_rollback() {
        let fx = Fixture::new("x19r-tail");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(130, vec![far.clone()]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        side.tip.store(160, Ordering::SeqCst);
        *side.tail.lock().expect("tail lock") = vec![{
            let __x162 = near.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        }];
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions
                 WHEN NEW.txid = X'{}'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                txid_hex(&near)
            ))
            .expect("trigger installs");
        let r = spv.pump(&watch);
        eprintln!("X19R round result: {r:?}");
        assert!(r.is_err(), "the tail event's booking fails the round");
        eprintln!(
            "X19R after cut: marker {:?} floor {:?}",
            fx.scanned_height(),
            growth_floor_key(&fx)
        );
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");
        // A fresh runtime, as after a kill.
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the next startup completes");
        spv.pump(&watch).expect("a round");
        spv.pump(&watch).expect("a round");
        eprintln!(
            "X19R end: marker {:?} floor {:?} unspent {}",
            fx.scanned_height(),
            growth_floor_key(&fx),
            fx.count(UNSPENT_SUM)
        );
        assert_eq!(
            fx.count(UNSPENT_SUM),
            200_000,
            "the block-130 payment to the newly covered address is booked"
        );
    }

    /// X19-R finding 1, the fork rescan's site. A quiet round takes the
    /// marker to 160 (the payment to external 60 at 145 is outside the
    /// window). Then a fork at 140: its new branch pays external 45 at
    /// 150, first seen in the fork rescan, whose persist puts the marker
    /// back at 160 — and the round is cut before the growth block's
    /// rollback (the side refuses the grown watch). Before X19-R nothing
    /// was stored: the next start resumed at 161 and the payment at 145
    /// stayed unbooked. Now the growing mark stores the round's floor
    /// (the fork, 140) and the next start re-checks 141..=160.
    #[test]
    fn x19r_fork_rescan_payee_growth_cut_before_the_rollback() {
        let fx = Fixture::new("x19r-fork-rescan");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(145, vec![mid]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        side.tip.store(160, Ordering::SeqCst);
        spv.pump(&watch).expect("a quiet round");
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(fx.count(UNSPENT_SUM), 0, "external 60 is not watched yet");

        side.txs
            .lock()
            .expect("txs lock")
            .entry(150)
            .or_default()
            .push(near);
        *side.reorg.lock().expect("reorg lock") = Some(140);
        side.fail_extend.store(true, Ordering::SeqCst);
        assert!(
            spv.pump(&watch).is_err(),
            "the growth block's hand-over to the side fails"
        );
        let (marker, floor) = (fx.scanned_height(), growth_floor_key(&fx));
        eprintln!("X19R fork rescan cut: marker {marker:?} floor {floor:?}");
        assert_eq!(
            marker,
            Some(160),
            "the fork rescan's persist moved the marker"
        );
        assert_eq!(
            floor,
            Some(140),
            "the growing mark stored the round's floor"
        );

        // A fresh runtime, as after a kill.
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the next startup completes");
        spv.pump(&watch).expect("a round");
        assert_eq!(
            fx.count(UNSPENT_SUM),
            300_000,
            "the payment at 145 to the newly covered address is booked"
        );
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
    }

    /// A wallet whose first read after a coin was booked ends the round as a
    /// kill would: an error there has its own floor (`mark_payees`).
    struct CutWatch<'a> {
        inner: RtWatch,
        fx: &'a Fixture,
    }

    impl WalletWatch for CutWatch<'_> {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            assert_eq!(self.fx.count(UNSPENT_SUM), 0, "injected kill");
            self.inner.watch()
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            self.inner.mark_paid(hash)
        }

        fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
            self.inner.mark_paid_floored(hash, floor)
        }
    }

    /// P6-X98 (X69f review C5): the same cut when the fork rescan books a coin
    /// for an address that widens nothing (external 5 was used before): the
    /// coin is a gain whose spends in the rescanned blocks need the re-check,
    /// so its floor is stored before it is booked.
    #[test]
    fn x98_c5_a_fork_rescan_cut_after_it_booked_a_coin_leaves_the_floor() {
        let fx = Fixture::new("x98-c5");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        watch.mark_paid(&fx.hash(false, 5)).expect("used before");
        let cut = CutWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            fx: &fx,
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        side.tip.store(160, Ordering::SeqCst);
        spv.pump(&watch).expect("a quiet round");
        assert_eq!(fx.scanned_height(), Some(160));

        let coin = tx(&[], &[(fx.hash(false, 5), 100_000)], 1);
        let mut txs = side.txs.lock().expect("txs lock");
        txs.entry(150).or_default().push(coin);
        drop(txs);
        *side.reorg.lock().expect("reorg lock") = Some(140);
        let round = std::panic::AssertUnwindSafe(|| spv.pump(&cut));
        assert!(std::panic::catch_unwind(round).is_err(), "killed");
        drop(spv);
        assert_eq!(fx.scanned_height(), Some(160), "the rescan moved it");
        assert_eq!(fx.count(UNSPENT_SUM), 100_000, "the coin is booked");
        assert_eq!(growth_floor_key(&fx), Some(140));

        let mut spv = fx.spv(side);
        spv.startup(&watch).expect("the next startup completes");
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
    }

    /// A wallet whose marks are plain (`mark_paid_floored`'s default) and
    /// whose mark of `fail_on` fails.
    struct FlakyWatch {
        inner: RtWatch,
        fail_on: Hash160,
    }

    impl WalletWatch for FlakyWatch {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            self.inner.watch()
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            if *hash == self.fail_on {
                return Err(SpvError::Watch("injected mark failure".into()));
            }
            self.inner.mark_paid(hash)
        }
    }

    /// X19-R: a mark that fails part-way. A tail (mempool) tx pays
    /// external 45 — its mark grows the window — and external 10, whose
    /// mark fails, after step 2 put the marker at the tip. The wallet
    /// stores no floor with its marks, so the runtime stores it from the
    /// wider watch before returning the mark's error.
    #[test]
    fn x19r_partial_mark_failure_leaves_the_floor() {
        let fx = Fixture::new("x19r-partial-mark");
        let both = tx(
            &[],
            &[(fx.hash(false, 45), 100_000), (fx.hash(false, 10), 50_000)],
            1,
        );
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(130, vec![far]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let flaky = FlakyWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            fail_on: fx.hash(false, 10),
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&flaky).expect("the startup completes");
        side.tip.store(160, Ordering::SeqCst);
        *side.tail.lock().expect("tail lock") = vec![{
            let __x162 = both;
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        }];
        let r = spv.pump(&flaky);
        assert!(r.is_err(), "the failed mark fails the round");
        let (marker, floor) = (fx.scanned_height(), growth_floor_key(&fx));
        eprintln!("X19R partial mark: marker {marker:?} floor {floor:?}");
        assert_eq!(marker, Some(160));
        assert_eq!(floor, Some(100), "the wider watch stored the floor");

        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the next startup completes");
        spv.pump(&watch).expect("a round");
        assert_eq!(
            fx.count(UNSPENT_SUM),
            200_000,
            "the block-130 payment to the newly covered address is booked"
        );
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// X19-R reviewer note (`cap_scanned_height`'s floor drop assumes the
    /// runtime's watch is the stored one). A tail cut as in the repro
    /// leaves the window grown on disk, this runtime's watch narrow and
    /// the floor at 100. The next round's re-check waits (the header store
    /// does not reach 101 yet) and brings a fork at 90, below the floor:
    /// the rewind drops the floor, so only the fork rescan from 91 is left
    /// to find the payment at 130 — with the narrow watch it never did.
    /// The re-check adopts the stored window first, also while it waits.
    /// P6-X34: the fork rescan from 91 is below the stored headers (base
    /// 121) too, so it is held in the fork round (the marker stays at the
    /// fork) and runs, with the stored window, once the headers are there.
    #[test]
    fn x19r_fork_below_the_floor_after_a_cut_scans_with_the_stored_window() {
        let fx = Fixture::new("x19r-fork-below");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(130, vec![far]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        side.tip.store(160, Ordering::SeqCst);
        *side.tail.lock().expect("tail lock") = vec![{
            let __x162 = near.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        }];
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions
                 WHEN NEW.txid = X'{}'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                txid_hex(&near)
            ))
            .expect("trigger installs");
        assert!(spv.pump(&watch).is_err(), "the tail booking fails");
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), Some(100));

        // The same runtime: the re-check waits for headers, a fork at 90.
        side.store_base.store(121, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(90);
        spv.pump(&watch).expect("the fork round completes");
        assert_eq!(growth_floor_key(&fx), None, "the rewind to 90 dropped it");
        assert_eq!(
            fx.scanned_height(),
            Some(90),
            "the rescan from 91 waits for the headers: the marker stays at the fork"
        );
        assert_eq!(
            fx.count(UNSPENT_SUM),
            0,
            "nothing is scanned below the base"
        );
        assert!(spv.uncovered_below.is_some(), "the gap is reported");

        side.store_base.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(
            fx.count(UNSPENT_SUM),
            200_000,
            "the scan from 91 ran with the stored window and booked 130"
        );
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(spv.uncovered_below, None);
    }

    // ---- P6-X19: a pass cut after a batch grew the window ----

    /// The stored growth floor (`scan_growth_floor`); empty is unset.
    fn growth_floor_key(fx: &Fixture) -> Option<u64> {
        fx.db()
            .settings_get("scan_growth_floor")
            .expect("settings read")
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().expect("a height"))
    }

    const UNSPENT_SUM: &str =
        "SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL";

    /// The startup scan, cut mid-pass after a batch grew the window. Five
    /// 20-block batches; the payment to external 45 sits in batch 3 and
    /// grows the window, which then covers external 60, paid back in batch
    /// 1 (height 10). Batch 4 is cut by a peer error (a kill or a pause
    /// leaves the same files). Before P6-X19 the marker sat at batch 3's
    /// end (60) with the grown window stored and nothing on disk said the
    /// range still owed a re-cover: the next start resumed at 61 and the
    /// payment at height 10 stayed unbooked until a full rescan. Now the
    /// growing batch stores the pass's floor first; the next start
    /// re-checks 1..=60 with the grown window WITHOUT moving the marker
    /// (the owner's resume rule), clears the floor and scans on from 61.
    #[test]
    fn p6_x19_startup_cut_after_a_growing_batch_rechecks_and_keeps_the_marker() {
        let fx = Fixture::new("x19-start-cut");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(10, vec![far]);
        txs.insert(50, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        side.fail_on_call.store(4, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        assert!(spv.startup(&watch).is_err(), "batch 4 fails the startup");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the growing batch's own payment is booked"
        );
        assert_eq!(
            fx.scanned_height(),
            Some(60),
            "the cut pass keeps its resume point (the growing batch's end)"
        );
        let floor_after_cut = growth_floor_key(&fx);

        // The next start (a fresh sync runtime, as after a kill). Every
        // batch records the marker it finds on disk.
        side.fail_on_call.store(0, Ordering::SeqCst);
        type Seen = Arc<Mutex<Vec<(u64, Option<u64>)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        {
            let seen = seen.clone();
            let path = fx.path.clone();
            *side.hook.lock().expect("hook lock") = Some(Box::new(move |start| {
                let marker = WalletDb::open(&path)
                    .expect("wallet db opens")
                    .settings_get("scanned_height")
                    .expect("settings read")
                    .and_then(|s| s.parse().ok());
                seen.lock().expect("seen lock").push((start, marker));
            }));
        }
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the next startup completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the earlier payment to the newly covered address is booked"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(fx.scanned_height(), Some(100));
        let seen = seen.lock().expect("seen lock").clone();
        assert_eq!(
            seen.first().map(|(start, _)| *start),
            Some(1),
            "the re-check starts at the floor + 1: {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|(_, marker)| marker.is_some_and(|m| m >= 60)),
            "the marker never went back below its resume point: {seen:?}"
        );
        assert_eq!(
            floor_after_cut,
            Some(0),
            "the growing batch stored the pass's floor"
        );
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
    }

    /// The steady round's growth pass, the same cut. The round's step 2
    /// books the payment to external 45 (height 150) and the window grows
    /// to cover external 60. P6-X69: the marker stays at the tip (160) and
    /// the round's re-check streams 101..=160 in 20-block batches with the
    /// grown window: batch 2 books the payment to external 60 (height
    /// 130), which grows the window again, now over external 100, paid in
    /// batch 1 (height 105). `cut` 3: batch 3 of that pass fails. `cut` 4:
    /// the pass ends and the FIRST batch of the next pass fails. Before
    /// P6-X19 the payment at 105 was never booked in either case. Now the
    /// next round re-checks from the floor (a growth resets the cursor) and
    /// the marker never moves.
    #[test]
    fn p6_x19_pump_cut_after_a_growing_batch_rechecks_and_keeps_the_marker() {
        for (cut, kept) in [(3u32, 160u64), (4, 160)] {
            let fx = Fixture::new(&format!("x19-pump-cut-{cut}"));
            let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
            let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
            let far = tx(&[], &[(fx.hash_beyond(100), 400_000)], 3);
            let mut txs = BTreeMap::new();
            txs.insert(105, vec![far]);
            txs.insert(130, vec![mid]);
            txs.insert(150, vec![near]);
            let mut side = PumpSide::new(&fx.path, 100, txs);
            side.step = 20;
            let side = Arc::new(side);
            let watch = RtWatch::new(fx.rt.clone(), false);
            let mut spv = fx.spv(side.clone());
            spv.startup(&watch).expect("the startup completes");
            assert_eq!(fx.scanned_height(), Some(100));

            side.tip.store(160, Ordering::SeqCst);
            side.batch_calls.store(0, Ordering::SeqCst);
            side.fail_on_batch.store(cut, Ordering::SeqCst);
            assert!(spv.pump(&watch).is_err(), "cut {cut}: the round fails");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                2,
                "cut {cut}: external 45 (step 2) and external 60 (the growing batch) are booked"
            );
            assert_eq!(
                fx.scanned_height(),
                Some(kept),
                "cut {cut}: the marker stays at the tip (P6-X69: no rollback)"
            );
            let floor_after_cut = growth_floor_key(&fx);

            side.fail_on_batch.store(0, Ordering::SeqCst);
            spv.pump(&watch).expect("the next round completes");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                3,
                "cut {cut}: the earlier payment to the newly covered address is booked"
            );
            assert_eq!(
                fx.count(UNSPENT_SUM),
                700_000,
                "cut {cut}: the three coins, once"
            );
            assert_eq!(fx.scanned_height(), Some(160));
            assert_eq!(
                floor_after_cut,
                Some(100),
                "cut {cut}: the growing batch stored the round's floor"
            );
            assert_eq!(
                growth_floor_key(&fx),
                None,
                "cut {cut}: the re-check cleared it"
            );
            // A further round books nothing twice.
            spv.pump(&watch).expect("a quiet round");
            assert_eq!(fx.count(UNSPENT_SUM), 700_000, "cut {cut}: still once");
            assert_eq!(fx.count("SELECT COUNT(*) FROM utxos"), 3);
        }
    }

    /// The re-check itself is cut (its second batch fails): the floor stays
    /// set, the marker stays, and the next start runs the re-check again.
    #[test]
    fn p6_x19_interrupted_recheck_keeps_the_floor_and_resumes() {
        let fx = Fixture::new("x19-recheck-cut");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(30, vec![far]);
        txs.insert(50, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        side.fail_on_call.store(4, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(fx.spv(side.clone()).startup(&watch).is_err(), "the cut");
        assert_eq!(fx.scanned_height(), Some(60));

        // The second start: the re-check's batch 2 (21..=40) fails.
        side.calls.store(0, Ordering::SeqCst);
        side.fail_on_call.store(2, Ordering::SeqCst);
        assert!(
            fx.spv(side.clone()).startup(&watch).is_err(),
            "the re-check is cut"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(60), "the marker stays");
        let floor_after_second_cut = growth_floor_key(&fx);

        // The third start finishes it.
        side.fail_on_call.store(0, Ordering::SeqCst);
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the third start completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the earlier payment is booked"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(
            floor_after_second_cut,
            Some(0),
            "a cut re-check leaves the floor set"
        );
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// Two growths in one cut pass, and a growth chain in the re-check.
    /// External 45 (batch 3) grows the window over external 60; external
    /// 60 (batch 4) grows it over external 100. Batch 5 is cut. External
    /// 100 was paid at height 10 and external 140 at height 5: the
    /// re-check books 100 in its first pass, which grows the window over
    /// 140 — one more pass books that too, and only then the floor goes.
    #[test]
    fn p6_x19_two_growths_in_one_cut_pass() {
        let fx = Fixture::new("x19-two-growths");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let far = tx(&[], &[(fx.hash_beyond(100), 400_000)], 3);
        let deep = tx(&[], &[(fx.hash_beyond(140), 800_000)], 4);
        let mut txs = BTreeMap::new();
        txs.insert(5, vec![deep]);
        txs.insert(10, vec![far]);
        txs.insert(50, vec![near]);
        txs.insert(70, vec![mid]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        side.fail_on_call.store(5, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(fx.spv(side.clone()).startup(&watch).is_err(), "the cut");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 2);
        assert_eq!(fx.scanned_height(), Some(80));
        let floor_after_cut = growth_floor_key(&fx);

        side.fail_on_call.store(0, Ordering::SeqCst);
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the next start completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            4,
            "both earlier payments are booked"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 1_500_000, "the four coins, once");
        assert_eq!(fx.count("SELECT COUNT(*) FROM utxos"), 4);
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(floor_after_cut, Some(0), "one floor for both growths");
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// A fork while the floor is set. The round's re-check is cut as above
    /// (marker 160, floor 100) and the header store does not reach the floor yet,
    /// so the next round's re-check waits. That round brings a fork.
    /// Fork at 110, above the floor: the marker is rewound to 110 as usual
    /// and the floor STAYS (100 < 110) — the fork rescan covers 111.. only,
    /// the payment at 105 is still owed and the re-check books it once the
    /// headers are there. Fork at 90, at or below the floor: the rescan
    /// from 91 covers everything the floor stood for, so the floor is
    /// dropped with the rewind. P6-X34: that rescan from 91 is itself below
    /// the stored headers (base 121), so it waits with the marker at the
    /// fork and runs in the round after the headers arrive. P6-X52a (X34
    /// review A-C5): so does the rescan from 111. The fork round reports
    /// its new tip (160) as a live round does; before, the runtime's tip
    /// stayed at 100 and the rescan from 111 slipped past the gate as
    /// "past the tip", a state the live side would refuse.
    #[test]
    fn p6_x19_fork_while_the_floor_is_set() {
        for (fork, floor_kept) in [(110u64, true), (90, false)] {
            let fx = Fixture::new(&format!("x19-fork-{fork}"));
            let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
            let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
            let far = tx(&[], &[(fx.hash_beyond(100), 400_000)], 3);
            let mut txs = BTreeMap::new();
            txs.insert(105, vec![far]);
            txs.insert(130, vec![mid]);
            txs.insert(150, vec![near]);
            let mut side = PumpSide::new(&fx.path, 100, txs);
            side.step = 20;
            let side = Arc::new(side);
            let watch = RtWatch::new(fx.rt.clone(), false);
            let mut spv = fx.spv(side.clone());
            spv.startup(&watch).expect("the startup completes");
            side.tip.store(160, Ordering::SeqCst);
            side.batch_calls.store(0, Ordering::SeqCst);
            side.fail_on_batch.store(3, Ordering::SeqCst);
            assert!(spv.pump(&watch).is_err(), "fork {fork}: the cut");
            side.fail_on_batch.store(0, Ordering::SeqCst);
            assert_eq!(fx.scanned_height(), Some(160));
            assert_eq!(growth_floor_key(&fx), Some(100));

            // The fork round; the store's base (121) is above the floor.
            side.store_base.store(121, Ordering::SeqCst);
            *side.reorg.lock().expect("reorg lock") = Some(fork);
            // The round's new tip (a live round reports it with the fork).
            side.tail.lock().expect("tail lock").push(SpvEvent::Tip {
                height: 160,
                hash: Hash256::of(&[0x19; 32]),
                pow_verified_through: 160,
                chainlocked_height: None,
                agreed: true,
            });
            spv.pump(&watch).expect("the fork round completes");
            assert_eq!(
                fx.scanned_height(),
                Some(fork),
                "fork {fork}: the rescan from below the stored headers waits at the fork"
            );
            assert!(
                spv.uncovered_below.is_some(),
                "fork {fork}: the round reports the gap"
            );
            if floor_kept {
                assert_eq!(
                    growth_floor_key(&fx),
                    Some(100),
                    "fork {fork}: the floor is still below the rewound marker — it stays"
                );
            } else {
                assert_eq!(
                    growth_floor_key(&fx),
                    None,
                    "fork {fork}: the rewind took the marker to the floor or below — it goes"
                );
            }

            // The headers are there: the re-check (if still owed) runs.
            side.store_base.store(0, Ordering::SeqCst);
            spv.pump(&watch).expect("the next round completes");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                3,
                "fork {fork}: every payment is booked"
            );
            assert_eq!(fx.count(UNSPENT_SUM), 700_000, "fork {fork}: once");
            assert_eq!(fx.count("SELECT COUNT(*) FROM utxos"), 3, "fork {fork}");
            assert_eq!(fx.scanned_height(), Some(160), "fork {fork}");
            assert_eq!(growth_floor_key(&fx), None, "fork {fork}");
        }
    }

    /// A floor without a marker (a restore whose FIRST batch grew the
    /// window and was then not stored): nothing is recorded as scanned, so
    /// the next start scans from the wallet's own floor with the grown
    /// window anyway. The floor owes nothing and is dropped; no re-check
    /// runs.
    #[test]
    fn p6_x19_floor_without_a_marker_is_dropped() {
        let fx = Fixture::new("x19-no-marker");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(5, vec![far]);
        txs.insert(10, vec![near.clone()]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions
                 WHEN NEW.txid = X'{}'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                txid_hex(&near)
            ))
            .expect("trigger installs");
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(
            fx.spv(side.clone()).startup(&watch).is_err(),
            "the first batch is not stored"
        );
        assert_eq!(fx.scanned_height(), None, "no marker yet");
        let floor_after_cut = growth_floor_key(&fx);
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");

        let calls = side.calls.load(Ordering::SeqCst);
        let mut spv = fx.spv(side.clone());
        assert_eq!(
            spv.recheck_grown_range(&watch).expect("no error"),
            Recheck::Done,
            "nothing is owed without a marker"
        );
        assert_eq!(side.calls.load(Ordering::SeqCst), calls, "no re-check ran");
        assert_eq!(growth_floor_key(&fx), None, "the floor is dropped");
        spv.startup(&watch).expect("the next start completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 2);
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(
            floor_after_cut,
            Some(0),
            "the growing batch stored it first"
        );
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// P6-X15-R2 (reviewer's test, folded in by P6-X19): a held growth
    /// rollback keeps its "set an unset marker" through every retry, also
    /// one a fork rewind starts (`pending_rollback` in
    /// `lower_scanned_height`); the lower target wins; a success drops the
    /// flag; neither path ever raises a set marker.

    #[test]
    fn p6_x15_held_rollback_keeps_set_if_unset_through_fork_retries() {
        let fx = Fixture::new("x15-lower-walk");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let mut spv = fx.spv(side);
        let del = |fx: &Fixture| {
            fx.db()
                .conn()
                .execute("DELETE FROM settings WHERE key = 'scanned_height'", [])
                .expect("delete");
        };
        del(&fx);
        assert_eq!(fx.scanned_height(), None);
        // 1. a fork alone never sets an unset marker
        spv.rewind_scanned_height(50).expect("fork on unset");
        assert_eq!(fx.scanned_height(), None, "fork set an unset marker");
        // 2. growth rollback pending, then forks (higher, lower), all failing
        block_rollback(&fx, 1000);
        assert!(spv.rollback_scanned_height(41).is_err());
        assert_eq!((spv.pending_rewind, spv.pending_rollback), (Some(41), true));
        assert!(spv.rewind_scanned_height(60).is_err());
        assert_eq!((spv.pending_rewind, spv.pending_rollback), (Some(41), true));
        assert!(spv.rewind_scanned_height(30).is_err());
        assert_eq!((spv.pending_rewind, spv.pending_rollback), (Some(30), true));
        assert_eq!(fx.scanned_height(), None);
        unblock_rollback(&fx);
        spv.rewind_scanned_height(70)
            .expect("retry by a fork rewind");
        assert_eq!(
            fx.scanned_height(),
            Some(30),
            "held rollback kept set-if-unset"
        );
        assert_eq!((spv.pending_rewind, spv.pending_rollback), (None, false));
        // 3. after success the flag is gone: a fork on an unset marker leaves it
        del(&fx);
        spv.rewind_scanned_height(10).expect("fork");
        assert_eq!(fx.scanned_height(), None, "flag leaked past a success");
        // 4. fork pending (set marker), then growth: lowest wins, never raised
        spv.rollback_scanned_height(90).expect("set");
        assert_eq!(fx.scanned_height(), Some(90));
        block_rollback(&fx, 1000);
        assert!(spv.rewind_scanned_height(50).is_err());
        assert_eq!(
            (spv.pending_rewind, spv.pending_rollback),
            (Some(50), false)
        );
        assert!(spv.rollback_scanned_height(41).is_err());
        assert_eq!((spv.pending_rewind, spv.pending_rollback), (Some(41), true));
        unblock_rollback(&fx);
        spv.rollback_scanned_height(80).expect("retry");
        assert_eq!(fx.scanned_height(), Some(41));
        // 5. neither ever raises a set marker
        spv.rollback_scanned_height(95).expect("no-op");
        spv.rewind_scanned_height(95).expect("no-op");
        assert_eq!(fx.scanned_height(), Some(41));
    }

    /// The floor cannot be written (a trigger on the key): the growing
    /// batch is NOT stored and the scan stops with a typed error; the
    /// runtime holds the floor and writes it before anything else on the
    /// retry, which then re-checks the range.
    #[test]
    fn p6_x19_failed_floor_write_stops_the_scan() {
        let fx = Fixture::new("x19-floor-write");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(10, vec![far]);
        txs.insert(50, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER nofloor BEFORE INSERT ON settings
                 WHEN NEW.key = 'scan_growth_floor' AND NEW.value <> ''
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger installs");
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        let err = spv.startup(&watch).expect_err("the scan stops");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(spv.pending_growth_floor, Some(0), "the floor is held");
        assert_eq!(
            fx.scanned_height(),
            Some(40),
            "the growing batch did not move the marker"
        );
        // While it cannot be written, the retry scans nothing.
        let asked = side.calls.load(Ordering::SeqCst);
        let err = spv.startup(&watch).expect_err("still stopped");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(
            side.calls.load(Ordering::SeqCst),
            asked,
            "nothing was scanned"
        );

        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER nofloor;")
            .expect("trigger drops");
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(spv.pending_growth_floor, None);
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the earlier payment to the newly covered address is booked"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), None);
    }

    // ---- P6-X50 (a4 fix-check): watch growth is membership, not length ----

    /// P6-X50: a wallet whose watch carries `extra` outpoints until `lost`
    /// is set — coins whose spends a `Tip` turned Final leave the wallet's
    /// set (the runtime's own copy keeps them until it adopts a new set).
    struct ShrinkWatch {
        inner: RtWatch,
        extra: Vec<OutPoint>,
        lost: AtomicBool,
    }

    impl WalletWatch for ShrinkWatch {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            let mut w = self.inner.watch()?;
            if !self.lost.load(Ordering::SeqCst) {
                w.outpoints.extend(self.extra.iter().copied());
            }
            Ok(w)
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            self.inner.mark_paid(hash)
        }

        fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
            self.inner.mark_paid_floored(hash, floor)
        }
    }

    /// P6-X50 (a4 fix-check, Fable F1), the pump growth block: the wallet's
    /// set LOST 100 outpoints (Final spends) and GAINED the addresses a
    /// payment to external 45 opened, so it is the shorter set. Growth is
    /// membership: the side gets the grown set, the round's floor is stored
    /// (P6-X69: the marker stays at the tip; seen here by cutting the
    /// re-check's first batch) and the earlier payment to external 60 is
    /// booked by the re-check. Before P6-X50 the length test saw no growth:
    /// the round ended at the tip with the narrow window and no re-check.
    #[test]
    fn x50_pump_growth_is_membership_when_the_wallet_set_lost_outpoints() {
        let fx = Fixture::new("x50-shrink");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(110, vec![far]);
        txs.insert(130, vec![near]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let extra: Vec<OutPoint> = (0..100u32)
            .map(|i| OutPoint {
                txid: tx(&[], &[(fx.hash(true, 0), 1)], 1_000 + i).txid(),
                vout: 0,
            })
            .collect();
        let watch = ShrinkWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            extra: extra.clone(),
            lost: AtomicBool::new(false),
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.watch().outpoints.len(), 100, "the runtime holds them");
        let narrow = spv.watch().len();

        // A Tip turned the spends Final: the coins leave the wallet's set.
        watch.lost.store(true, Ordering::SeqCst);
        side.tip.store(160, Ordering::SeqCst);
        side.fail_scans.store(1, Ordering::SeqCst);
        let r = spv.pump(&watch);
        assert!(
            r.is_err(),
            "the growth re-check ran (its first batch is cut): {r:?}"
        );
        let handed = side.extends.lock().expect("extends lock").clone();
        assert_eq!(handed.len(), 1, "the side got the grown set once");
        let grown = &handed[0].1;
        assert!(grown.len() < narrow, "the grown set is the SHORTER one");
        assert!(grown.hash160s.contains(&fx.hash_beyond(60)));
        assert!(
            !grown.outpoints.iter().any(|o| extra.contains(o)),
            "the adopted set drops the spent coins"
        );
        assert_eq!(spv.watch(), grown, "the runtime adopted it");
        assert_eq!(
            fx.scanned_height(),
            Some(160),
            "P6-X69: the marker did not go back"
        );
        assert_eq!(
            growth_floor_key(&fx),
            Some(100),
            "the round's floor is stored: the range is owed its re-check"
        );

        spv.pump(&watch).expect("the next round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the payment at 110 to the newly covered address is booked"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000);
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// P6-X50 (a4 fix-check, Fable F1): a set that only LOST elements is
    /// not growth — no hand-over to the side, no floor, no rollback.
    #[test]
    fn x50_a_wallet_set_that_only_lost_outpoints_is_not_growth() {
        let fx = Fixture::new("x50-lost-only");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![pay.clone()]);
        txs.insert(130, vec![pay]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = ShrinkWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            extra: vec![OutPoint {
                txid: tx(&[], &[(fx.hash(true, 0), 1)], 77).txid(),
                vout: 0,
            }],
            lost: AtomicBool::new(false),
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        let held = spv.watch().clone();
        let calls = side.extends.lock().expect("extends lock").len();
        watch.lost.store(true, Ordering::SeqCst);
        side.tip.store(160, Ordering::SeqCst);
        // A cut growth pass would fail the round: none may run.
        side.fail_scans.store(1, Ordering::SeqCst);
        spv.pump(&watch).expect("no growth rescan runs");
        assert_eq!(side.extends.lock().expect("extends lock").len(), calls);
        assert_eq!(spv.watch(), &held, "the runtime keeps its (wider) set");
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(fx.scanned_height(), Some(160));
        assert!(!watch_gained(&held, &watch.watch().expect("watch")));
    }

    /// P6-X50 (a4 fix-check, GPT F1): a tail `Seen` pays external 45 while
    /// the marker sits at the tip (100); the mark is stored with its floor
    /// (100 = the marker) and the booking fails, so the round is cut before
    /// the growth block: this runtime and the side keep the narrow window.
    /// The next round's re-check finds a floor that owes no replay — but
    /// it adopts the stored window FIRST, so the scan from the marker runs
    /// with it. Before P6-X50 the floor was cleared and the function left
    /// before the adoption: the side scanned on with the narrow window.
    #[test]
    fn x50_floor_at_the_marker_still_adopts_the_stored_window() {
        let fx = Fixture::new("x50-f1");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(130, vec![far]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        *side.tail.lock().expect("tail lock") = vec![{
            let __x162 = near.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        }];
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions
                 WHEN NEW.txid = X'{}'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                txid_hex(&near)
            ))
            .expect("trigger installs");
        assert!(spv.pump(&watch).is_err(), "the tail booking fails");
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), Some(100), "floor = marker");
        let gained = fx.hash_beyond(60);
        assert!(
            !spv.watch().hash160s.contains(&gained),
            "the cut round left the runtime's window narrow"
        );
        assert!(side.extends.lock().expect("extends lock").is_empty());

        // A quiet round (no new block, no tail event).
        let rounds = side.rounds.load(Ordering::SeqCst);
        spv.pump(&watch).expect("a quiet round");
        let handed = side.extends.lock().expect("extends lock").clone();
        assert_eq!(handed.len(), 1, "the side got the stored window");
        assert_eq!(
            handed[0].0, rounds,
            "before the side's round ran (so before any batch moved the marker)"
        );
        assert!(handed[0].1.hash160s.contains(&gained));
        assert!(spv.watch().hash160s.contains(&gained));
        assert_eq!(growth_floor_key(&fx), None, "nothing is replayed");
        assert_eq!(fx.scanned_height(), Some(100));

        side.tip.store(160, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(
            fx.count(UNSPENT_SUM),
            200_000,
            "the block-130 payment to the newly covered address is booked"
        );
    }

    /// P6-X50 (a4 fix-check, GPT F3): the re-check's scan fails (too few
    /// scan peers) while a floor is set. The round still runs the side
    /// (its header pass lives there) and its scan step, then returns the
    /// error; the floor stays, and the next round re-checks. Before P6-X50
    /// the error left the round before the side ran, every round, for as
    /// long as the scan peers were away.
    #[test]
    fn x50_failed_recheck_scan_still_runs_the_round() {
        let fx = Fixture::new("x50-f3");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let far = tx(&[], &[(fx.hash_beyond(100), 400_000)], 3);
        let mut txs = BTreeMap::new();
        txs.insert(105, vec![far]);
        txs.insert(130, vec![mid]);
        txs.insert(150, vec![near]);
        let mut side = PumpSide::new(&fx.path, 100, txs);
        side.step = 20;
        let side = Arc::new(side);
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        // The X19 cut: the round's re-check's third batch fails.
        side.tip.store(160, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(3, Ordering::SeqCst);
        assert!(spv.pump(&watch).is_err(), "the cut");
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), Some(100));

        // The re-check's first batch fails; a new block is out.
        side.tip.store(180, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(1, Ordering::SeqCst);
        let rounds = side.rounds.load(Ordering::SeqCst);
        let r = spv.pump(&watch);
        assert!(r.is_err(), "the re-check's error is still returned: {r:?}");
        assert_eq!(
            side.rounds.load(Ordering::SeqCst),
            rounds + 1,
            "the side's round (the header pass) ran all the same"
        );
        assert_eq!(growth_floor_key(&fx), Some(100), "the floor stays");
        assert_eq!(fx.scanned_height(), Some(180), "the scan step went on");

        side.fail_on_batch.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 3);
        assert_eq!(fx.count(UNSPENT_SUM), 700_000, "the three coins, once");
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
        assert_eq!(fx.scanned_height(), Some(180));
    }

    /// P6-X50 (a4 fix-check, GPT F6): a growth floor that cannot be READ
    /// is an error, never "no floor". Floor 100 and marker 160 are on
    /// disk; the settings read fails (the table is away): the re-check
    /// reports the error and nothing moves. Once the read works, the
    /// re-check runs and clears the floor. Before P6-X50 the failed read
    /// was `Done`: the round scanned on from the marker.
    #[test]
    fn x50_unreadable_growth_floor_is_an_error() {
        let fx = Fixture::new("x50-f6");
        fx.db()
            .settings_set("scanned_height", "160")
            .expect("marker");
        fx.db()
            .settings_set("scan_growth_floor", "100")
            .expect("floor");
        let side = Arc::new(PumpSide::new(&fx.path, 160, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        fx.db()
            .conn()
            .execute_batch("ALTER TABLE settings RENAME TO settings_away;")
            .expect("the table goes away");
        let r = spv.recheck_grown_range(&watch);
        fx.db()
            .conn()
            .execute_batch("ALTER TABLE settings_away RENAME TO settings;")
            .expect("the table comes back");
        assert!(
            matches!(r, Err(CoreError::Io(_))),
            "an unreadable floor: {r:?}"
        );
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), Some(100), "still owed");

        spv.startup(&watch).expect("the startup completes");
        assert_eq!(growth_floor_key(&fx), None, "the re-check ran");
        assert_eq!(fx.scanned_height(), Some(160));
    }

    // ---- P6-X27: scan / reorg durability ----

    /// The followed-fork note the live side writes before it truncates.
    fn fork_note(fx: &Fixture) -> Option<String> {
        fx.db()
            .settings_get(rl_spv::live::FORK_FOLLOWED_SETTING)
            .expect("settings read")
    }

    fn note_fork(fx: &Fixture, fork: u64) {
        fx.db()
            .settings_set(rl_spv::live::FORK_FOLLOWED_SETTING, &fork.to_string())
            .expect("the side's note");
    }

    /// a4F F3: the marker lags below the fork (100; the round's step 2
    /// failed before its first batch) and a fork at 150 arrives. The fork
    /// rescan must start at the marker read after the rewind (101), not at
    /// the fork (151): the payment at 120 is booked before the marker moves
    /// to the tip. Before X27 the rescan from 151 wrote the marker at 160
    /// and 101..=150 were never asked again.
    #[test]
    fn x27_fork_rescan_starts_at_the_marker_below_the_fork() {
        let fx = Fixture::new("x27-f3");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        side.txs.lock().expect("txs lock").insert(120, vec![pay]);
        side.tip.store(160, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(150);
        spv.pump(&watch).expect("the fork round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the payment below the fork is booked"
        );
        assert_eq!(fx.scanned_height(), Some(160));
    }

    /// P6-X34 (X27-R note 2): a fork at 150 while the marker lags at 100,
    /// so the fork rescan starts at 101, and the stored headers start
    /// above it (110). The rescan is held: nothing is scanned and the
    /// marker stays. Once the store covers 101 the next round scans from
    /// there and books the payment at 120. Without the gate the rescan ran
    /// from the uncovered start at once (a live side would raise it to its
    /// base and the marker would pass the blocks between).
    #[test]
    fn x34_fork_rescan_below_the_stored_headers_waits_for_coverage() {
        let fx = Fixture::new("x34-fork-gate");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        side.txs.lock().expect("txs lock").insert(120, vec![pay]);
        side.tip.store(160, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(150);
        // The round's new tip (a live round reports it with the fork).
        side.tail.lock().expect("tail lock").push(SpvEvent::Tip {
            height: 160,
            hash: Hash256::of(&[0x34; 32]),
            pow_verified_through: 160,
            chainlocked_height: None,
            agreed: true,
        });
        side.store_base.store(110, Ordering::SeqCst);
        spv.pump(&watch).expect("the held fork round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            0,
            "no rescan from a start below the stored headers"
        );
        assert_eq!(fx.scanned_height(), Some(100), "the marker does not move");
        assert!(spv.uncovered_below.is_some(), "the round reports the gap");

        side.store_base.store(0, Ordering::SeqCst);
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the payment is booked once the headers cover the marker"
        );
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(spv.uncovered_below, None);
    }

    /// P6-X34 (a4 Gemini p1 F3): a followed-fork note that does not parse
    /// reads as 0, a full rollback: the marker is rewound to 0 and the
    /// fork rescan would start at 1, below the stored headers (base 50).
    /// The rescan is held: nothing is scanned from 1, the marker stays at
    /// 0 (never at the tip over `[1..50)`), and the round reports the gap
    /// until the store covers the start. Then the next round scans from 1.
    #[test]
    fn x34_corrupt_fork_note_rescan_waits_for_coverage() {
        let fx = Fixture::new("x34-corrupt-note");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        side.txs.lock().expect("txs lock").insert(70, vec![pay]);
        side.store_base.store(50, Ordering::SeqCst);
        fx.db()
            .settings_set(rl_spv::live::FORK_FOLLOWED_SETTING, "corrupt")
            .expect("the damaged note");
        for round in 1..=2 {
            spv.pump(&watch).expect("a held round completes");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                0,
                "round {round}: no scan from 1 below the stored headers"
            );
            assert_eq!(
                fx.scanned_height(),
                Some(0),
                "round {round}: the marker stays at the rollback point"
            );
            assert!(
                spv.uncovered_below.is_some(),
                "round {round}: the gap is reported"
            );
        }

        side.store_base.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the payment is booked by the scan from 1"
        );
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.uncovered_below, None);
    }

    /// a4G F2 / design T2: the side noted and reported a fork at 90, the
    /// round's rewind could not be written (held only in memory), and the
    /// process ended. The restarted side reports no fork (its store already
    /// follows the new branch). The note makes the restart roll back to 90:
    /// the new branch's payment at 95 is booked and the note is cleared.
    /// Before X27 the restart resumed at 101 and the payment was missed.
    #[test]
    fn x27_lost_rewind_is_booked_by_the_next_start() {
        let fx = Fixture::new("x27-t2");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        {
            let mut spv = fx.spv(side.clone());
            spv.startup(&watch).expect("the startup completes");
            side.txs.lock().expect("txs lock").insert(95, vec![pay]);
            side.tip.store(105, Ordering::SeqCst);
            note_fork(&fx, 90);
            *side.reorg.lock().expect("reorg lock") = Some(90);
            fx.db()
                .conn()
                .execute_batch(
                    "CREATE TRIGGER norewind BEFORE INSERT ON settings
                     WHEN NEW.key = 'scanned_height' AND CAST(NEW.value AS INTEGER) < 100
                     BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                )
                .expect("trigger installs");
            let err = spv
                .pump(&watch)
                .expect_err("the failed rewind stops the round");
            assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
            assert_eq!(fx.scanned_height(), Some(100));
        } // the process ends: the held rewind was only in memory
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER norewind;")
            .expect("trigger drops");
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the restart completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the restart re-scanned from the fork: the branch payment is booked"
        );
        assert_eq!(fx.scanned_height(), Some(105));
        assert_eq!(fork_note(&fx).as_deref(), Some(""), "the note is cleared");
    }

    /// Design T4: the side noted a fork at 90 but its round carries no
    /// `Reorg` (the header pass failed after the truncation). The same round
    /// books it from the note: the old branch's row at 95 goes back to
    /// Pending, the batch is stored without its marker, the fork rescan
    /// books the new branch's payment at 97, and the note is cleared.
    #[test]
    fn x27_noted_fork_without_a_head_reorg_rolls_back_in_the_same_round() {
        let fx = Fixture::new("x27-t4");
        let old = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let new = tx(&[], &[(fx.hash(false, 1), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(95, vec![old.clone()]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        let mined_at = |t: &RawTx, h: &str| {
            fx.count(&format!(
                "SELECT COUNT(*) FROM transactions WHERE txid = X'{}' AND height {h}",
                txid_hex(t)
            ))
        };
        assert_eq!(mined_at(&old, "= 95"), 1);

        let mut branch = BTreeMap::new();
        branch.insert(97, vec![new.clone()]);
        *side.txs.lock().expect("txs lock") = branch;
        side.tip.store(105, Ordering::SeqCst);
        note_fork(&fx, 90);
        spv.pump(&watch).expect("the round completes");
        assert_eq!(mined_at(&old, "IS NULL"), 1, "the orphaned row is Pending");
        assert_eq!(mined_at(&new, "= 97"), 1, "the branch payment is booked");
        assert_eq!(fx.scanned_height(), Some(105));
        assert_eq!(fork_note(&fx).as_deref(), Some(""), "the note is cleared");
    }

    /// Design T5: the note cannot be cleared. The round stops after the
    /// rewind and before any batch is stored (the payment at 103 is not
    /// booked, the marker is the fork). Once the clear works the next round
    /// books the payment once.
    #[test]
    fn x27_failed_note_clear_stops_the_round_before_any_batch() {
        let fx = Fixture::new("x27-t5");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        side.txs.lock().expect("txs lock").insert(103, vec![pay]);
        side.tip.store(105, Ordering::SeqCst);
        note_fork(&fx, 90);
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER noclear BEFORE INSERT ON settings
                 WHEN NEW.key = 'fork_followed_at' AND NEW.value = ''
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger installs");
        let err = spv
            .pump(&watch)
            .expect_err("the failed clear stops the round");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);
        assert_eq!(fx.scanned_height(), Some(90));

        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER noclear;")
            .expect("trigger drops");
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(fork_note(&fx).as_deref(), Some(""));
        assert_eq!(fx.count("SELECT COUNT(txid) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(105));
    }

    /// a4F F6 (a): a quiet round (marker at the tip, nothing delivered)
    /// writes nothing. Before X27 every round committed its empty batch
    /// with the same marker again.
    #[test]
    fn x27_quiet_rounds_commit_nothing() {
        let fx = Fixture::new("x27-f6-quiet");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        reset_sync_counters();
        for _ in 0..3 {
            spv.pump(&watch).expect("a quiet round");
        }
        assert_eq!(sync_counters().txs_committed, 0, "{:?}", sync_counters());
        assert_eq!(fx.scanned_height(), Some(100));
    }

    /// a4F F6 (b) / a4N F2: the last batch of a scan carries `ScanDone`
    /// (every completed live scan ends with it). Its events and its marker
    /// still commit in ONE transaction: a marker write that rolls the
    /// transaction back leaves neither, and the round fails. Before X27
    /// `ScanDone` committed the events early, so the payment stayed booked
    /// with the marker behind it, in two transactions.
    #[test]
    fn x27_scan_done_keeps_the_events_and_the_marker_in_one_transaction() {
        let fx = Fixture::new("x27-f6-done");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        side.txs.lock().expect("txs lock").insert(103, vec![pay]);
        side.tip.store(105, Ordering::SeqCst);
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER boom BEFORE INSERT ON settings
                 WHEN NEW.key = 'scanned_height' AND NEW.value = '105'
                 BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;",
            )
            .expect("trigger installs");
        // The pump marks a batch's payees before it books it.
        watch.mark_paid(&fx.hash(false, 0)).expect("payee row");
        let mut events = side.events_from(101);
        events.push(SpvEvent::ScanDone);
        let res = spv.apply_scan_batch_with_marker(&events, Some(105));
        assert!(res.is_err(), "the batch was not stored: {res:?}");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);
        assert_eq!(fx.scanned_height(), Some(100));

        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");
        reset_sync_counters();
        spv.apply_scan_batch_with_marker(&events, Some(105))
            .expect("the batch is stored");
        assert_eq!(sync_counters().txs_committed, 1, "one transaction");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(105));
    }

    // ---- P6-X69: one scan, then only new blocks (X69-DESIGN §5, T4-T8) ----

    /// The stored re-check cursor (`scan_recheck_through`); empty is unset.
    fn x69_cursor(fx: &Fixture) -> Option<u64> {
        fx.db()
            .settings_get(RECHECK_CURSOR_KEY)
            .expect("settings read")
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().expect("a height"))
    }

    /// What one `scan_batch` call found on disk when it was asked.
    #[derive(Clone, Copy, Debug)]
    struct X69Ask {
        start: u64,
        marker: Option<u64>,
        cursor: Option<u64>,
        unspent: i64,
    }

    /// Record every `scan_batch` ask of `side` with the files' state.
    fn x69_record(fx: &Fixture, side: &ScriptSide) -> Arc<Mutex<Vec<X69Ask>>> {
        let seen: Arc<Mutex<Vec<X69Ask>>> = Arc::new(Mutex::new(Vec::new()));
        let (out, path) = (seen.clone(), fx.path.clone());
        *side.hook.lock().expect("hook lock") = Some(Box::new(move |start| {
            let db = WalletDb::open(&path).expect("wallet db opens");
            let num = |key: &str| {
                db.settings_get(key)
                    .expect("settings read")
                    .filter(|s| !s.is_empty())
                    .and_then(|s| s.parse::<u64>().ok())
            };
            let unspent: i64 = db
                .conn()
                .query_row(UNSPENT_SUM, [], |r| r.get(0))
                .expect("the unspent sum");
            out.lock().expect("seen lock").push(X69Ask {
                start,
                marker: num("scanned_height"),
                cursor: num(RECHECK_CURSOR_KEY),
                unspent,
            });
        }));
        seen
    }

    /// T4. The main pass is cut after two batches (a kill leaves the same
    /// files) and the app starts again. The scan resumes at the cut pass's
    /// marker + 1; its fourth batch books the payment to external 45,
    /// which grows the window over external 60, paid earlier (height 45).
    /// The re-check that follows covers 41..=100 once and books it. In the
    /// whole run `scanned_height` never decreases and nothing is asked
    /// from block 1 again. Before P6-X69 the growth rolled the marker back
    /// to the pass's start for a second full pass.
    #[test]
    fn x69_t4_cut_main_pass_resumes_and_the_marker_never_goes_back() {
        let fx = Fixture::new("x69-t4");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(45, vec![far]);
        txs.insert(70, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        let seen = x69_record(&fx, &side);
        side.fail_on_call.store(3, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(fx.spv(side.clone()).startup(&watch).is_err(), "the cut");
        assert_eq!(fx.scanned_height(), Some(40), "two batches are kept");
        let cut = seen.lock().expect("seen lock").len();

        side.fail_on_call.store(0, Ordering::SeqCst);
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the next start completes");
        let seen = seen.lock().expect("seen lock").clone();
        assert_eq!(
            seen[cut].start, 41,
            "the scan resumes at the kept marker + 1: {seen:?}"
        );
        assert!(
            seen[cut..].iter().all(|a| a.start >= 41),
            "nothing is asked from block 1 again: {seen:?}"
        );
        assert!(
            seen.windows(2)
                .all(|w| w[0].marker.unwrap_or(0) <= w[1].marker.unwrap_or(0)),
            "the marker never decreases: {seen:?}"
        );
        assert!(
            seen.windows(2).all(|w| w[0].unspent <= w[1].unspent),
            "the balance never falls (nothing was spent): {seen:?}"
        );
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the re-check booked the earlier payment"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(x69_cursor(&fx), None);
    }

    /// P6-X69e (X69 review C4): T4's cut on a restored wallet (scan start
    /// 21) whose first scan is still pending. The resumed pass (61..) books
    /// the payment to external 45, and external 60, now in the window, was
    /// paid at 30: the re-check covers the wallet's whole range. With a coin
    /// alone (external 5, used before the scan), or once the first scan has
    /// settled, it keeps T4's range.
    #[test]
    fn x69e_c4_a_resumed_first_scan_that_widens_rechecks_the_whole_range() {
        for (pending, index, first) in [
            (Some("1"), 45, 21),
            (Some("1"), 5, 61),
            (Some("0"), 45, 61),
            (None, 45, 61),
        ] {
            let case = format!("{pending:?}, external {index}");
            let fx = Fixture::new("x69e-c4");
            let db = WalletDb::open(&fx.path).expect("wallet db opens");
            db.settings_set("scan_from", "21").expect("settings write");
            drop(db);
            if let Some(value) = pending {
                x77_set_flag(&fx, value);
            }
            let near = tx(&[], &[(fx.hash(false, index), 100_000)], 1);
            let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
            let txs = BTreeMap::from([(30, vec![far]), (70, vec![near])]);
            let side = Arc::new(ScriptSide::new(100, 20, txs));
            let seen = x69_record(&fx, &side);
            side.fail_on_call.store(3, Ordering::SeqCst);
            let watch = RtWatch::new(fx.rt.clone(), false);
            watch.mark_paid(&fx.hash(false, 5)).expect("used before");
            assert!(fx.spv(side.clone()).startup(&watch).is_err(), "the cut");
            assert_eq!(fx.scanned_height(), Some(60));

            side.fail_on_call.store(0, Ordering::SeqCst);
            fx.spv(side.clone())
                .startup(&watch)
                .expect("the next start completes");
            let starts: Vec<u64> = seen
                .lock()
                .expect("seen lock")
                .iter()
                .skip(3)
                .map(|a| a.start)
                .collect();
            let whole = first == 21;
            // External 60's payment is a gain too: the range goes once more.
            let want: &[u64] = match whole {
                true => &[61, 81, 21, 41, 61, 81, 21, 41, 61, 81],
                false => &[61, 81, 61, 81],
            };
            assert_eq!(starts, want, "{case}");
            let booked = 1 + i64::from(whole);
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                booked,
                "{case}"
            );
            assert_eq!(fx.scanned_height(), Some(100), "{case}");
            assert_eq!(growth_floor_key(&fx), None, "{case}");
        }

        // A window the user widens mid-pass (a new address asked for) owes
        // the same: no payment marks it.
        let fx = Fixture::new("x69e-c4-derived");
        x77_set_flag(&fx, "1");
        fx.db().settings_set("scanned_height", "60").expect("write");
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let side = Arc::new(ScriptSide::new(100, 20, BTreeMap::from([(30, vec![far])])));
        let (derive, hash) = (RtWatch::new(fx.rt.clone(), false), fx.hash(false, 45));
        *side.hook.lock().expect("hook lock") = Some(Box::new(move |start| {
            if start == 81 {
                derive.mark_paid(&hash).expect("the window widens");
            }
        }));
        let watch = RtWatch::new(fx.rt.clone(), false);
        fx.spv(side).startup(&watch).expect("the start completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(growth_floor_key(&fx), None);

        // A Fast restore of this process proved the history: the one or two
        // blocks its server was behind keep their own floor.
        let fx = Fixture::new("x69e-c4-fast");
        x77_set_flag(&fx, "1");
        let mut spv = fx.spv(Arc::new(ScriptSide::new(100, 20, BTreeMap::new())));
        assert_eq!(spv.widened_floor(98).expect("readable"), 0);
        spv.fast_restored = true;
        assert_eq!(spv.widened_floor(98).expect("readable"), 98);
    }

    /// T5. The re-check is cut after three batches. Its cursor is on disk
    /// (one batch behind: 40), and the next start goes on at 41, not at
    /// the floor + 1, then scans only the blocks above the marker. Before
    /// P6-X69 an interrupted re-check started over from the floor.
    #[test]
    fn x69_t5_cut_recheck_resumes_at_its_cursor() {
        let fx = Fixture::new("x69-t5");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        // Calls 1-5: the main pass. 6-8: the re-check's batches to 60.
        side.fail_on_call.store(9, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(
            fx.spv(side.clone()).startup(&watch).is_err(),
            "the re-check is cut"
        );
        assert_eq!(fx.scanned_height(), Some(100), "the main pass is complete");
        assert_eq!(growth_floor_key(&fx), Some(0), "the range is still owed");
        assert_eq!(
            x69_cursor(&fx),
            Some(40),
            "the cursor: the end of the batch before the last one stored"
        );

        side.fail_on_call.store(0, Ordering::SeqCst);
        let seen = x69_record(&fx, &side);
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the next start completes");
        let starts: Vec<u64> = seen
            .lock()
            .expect("seen lock")
            .iter()
            .map(|a| a.start)
            .collect();
        assert_eq!(
            starts,
            vec![41, 61, 81, 101],
            "the re-check goes on after its cursor, then only new blocks"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 100_000, "the coin, once");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(x69_cursor(&fx), None, "the cursor goes with the floor");
    }

    /// T5b (cursor rule 1). The window grows INSIDE the re-check: its third
    /// batch books a payment to external 60, which widens the window. The
    /// blocks the cursor had passed (1..=10) were checked under the
    /// narrower window, so the cursor is emptied with that growth, and
    /// after a cut the next start re-checks from the floor + 1 again.
    #[test]
    fn x69_t5b_growth_in_the_recheck_resets_the_cursor() {
        let fx = Fixture::new("x69-t5b");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(25, vec![far]);
        txs.insert(50, vec![near]);
        let side = Arc::new(ScriptSide::new(100, 10, txs));
        let seen = x69_record(&fx, &side);
        // Calls 1-10: the main pass. 11-13: the re-check's batches to 30
        // (13 books the payment at 25). 14 is cut.
        side.fail_on_call.store(14, Ordering::SeqCst);
        let watch = RtWatch::new(fx.rt.clone(), false);
        assert!(
            fx.spv(side.clone()).startup(&watch).is_err(),
            "the re-check is cut"
        );
        let first = seen.lock().expect("seen lock").clone();
        assert_eq!(
            (first[12].start, first[12].cursor),
            (21, Some(10)),
            "the cursor was stored before the growth: {first:?}"
        );
        assert_eq!(
            (first[13].start, first[13].cursor),
            (31, None),
            "the growth emptied it: {first:?}"
        );
        assert_eq!(x69_cursor(&fx), None);
        assert_eq!(growth_floor_key(&fx), Some(0));
        assert_eq!(fx.scanned_height(), Some(100), "the marker stays");

        side.fail_on_call.store(0, Ordering::SeqCst);
        let from = first.len();
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the next start completes");
        let seen = seen.lock().expect("seen lock").clone();
        assert_eq!(
            seen[from].start, 1,
            "the range is covered again from the floor + 1: {seen:?}"
        );
        assert!(
            seen.windows(2)
                .all(|w| w[0].marker.unwrap_or(0) <= w[1].marker.unwrap_or(0)),
            "the marker never decreases: {seen:?}"
        );
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "both coins, once");
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(x69_cursor(&fx), None);
    }

    /// T5c (cursor rule 3). A fork below the cursor lowers it with the
    /// marker: the blocks above the fork are other blocks now. A fork
    /// above the cursor leaves it. A fork at or below the floor takes the
    /// floor and the cursor away together (the scan from the fork covers
    /// the range with today's window).
    #[test]
    fn x69_t5c_fork_below_the_cursor_lowers_it() {
        let fx = Fixture::new("x69-t5c");
        fx.db()
            .settings_set("scanned_height", "100")
            .expect("marker");
        fx.db()
            .settings_set("scan_growth_floor", "20")
            .expect("floor");
        fx.db()
            .settings_set(RECHECK_CURSOR_KEY, "60")
            .expect("cursor");
        let side = Arc::new(ScriptSide::new(100, 20, BTreeMap::new()));
        let mut spv = fx.spv(side);

        spv.rewind_scanned_height(80).expect("the rewind lands");
        assert_eq!(fx.scanned_height(), Some(80));
        assert_eq!(x69_cursor(&fx), Some(60), "a fork above the cursor");
        assert_eq!(growth_floor_key(&fx), Some(20));

        spv.rewind_scanned_height(50).expect("the rewind lands");
        assert_eq!(fx.scanned_height(), Some(50));
        assert_eq!(x69_cursor(&fx), Some(50), "lowered to the fork");
        assert_eq!(growth_floor_key(&fx), Some(20));

        spv.rewind_scanned_height(20).expect("the rewind lands");
        assert_eq!(fx.scanned_height(), Some(20));
        assert_eq!(growth_floor_key(&fx), None, "the marker reached the floor");
        assert_eq!(x69_cursor(&fx), None, "the cursor goes with the floor");
    }

    /// T6 (the hand-over; the round's own stop is in
    /// `tests/recheck_pause.rs`). A steady round publishes the driver's
    /// stop flag to the scan side and takes it back when it ends. Before
    /// P6-X69 a round published the pause token only: a scan inside a
    /// round never saw the app closing ("shutdown exceeded 5 s"). The flag
    /// itself is never set here (it is process-wide).
    #[test]
    fn x69_t6_a_round_hands_the_stop_flag_to_the_scan_side() {
        // Review r1 C10: the stop slots are process-wide.
        let _guard = crate::core::test_guard();
        let flag = Arc::new(AtomicBool::new(false));
        set_scan_stop_token(Some(flag.clone()));
        let held = Arc::strong_count(&flag);
        {
            let _round = publish_round_tokens();
            assert_eq!(
                Arc::strong_count(&flag),
                held + 1,
                "the scan side holds the round's stop flag"
            );
        }
        assert_eq!(
            Arc::strong_count(&flag),
            held,
            "and gives it back when the round ends"
        );
        set_scan_stop_token(None);
        assert_eq!(Arc::strong_count(&flag), held - 1);
    }

    /// T7. No "synced" while a re-check is owed, and the balance never
    /// falls. A steady round books a payment that grows the window; its
    /// re-check is cut by a peer error, twice (the second round with a new
    /// block). Each of those rounds ends on `Scanning`, the second says no
    /// `SteadyState` at all, and only the round whose re-check completes
    /// ends on `SteadyState`. The unspent sum only rises.
    #[test]
    fn x69_t7_no_steady_state_while_a_recheck_is_owed() {
        let fx = Fixture::new("x69-t7");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(130, vec![mid]);
        txs.insert(150, vec![near]);
        let mut side = PumpSide::new(&fx.path, 100, txs);
        side.step = 20;
        let side = Arc::new(side);
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(
            syncs.last().map(|p| p.phase),
            Some(SyncPhase::SteadyState),
            "a start that owes nothing is settled"
        );
        let mut sums = vec![fx.count(UNSPENT_SUM)];

        // Round A: step 2 books the payment at 150 (the window grows); the
        // re-check's first batch fails.
        side.tip.store(160, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(1, Ordering::SeqCst);
        assert!(spv.pump(&watch).is_err(), "the re-check is cut");
        assert_eq!(growth_floor_key(&fx), Some(100));
        sums.push(fx.count(UNSPENT_SUM));
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(
            syncs.last().map(|p| p.phase),
            Some(SyncPhase::Scanning),
            "the round ends on Scanning: the re-check is owed ({syncs:?})"
        );

        // Round B: a new block, the floor still stands, the re-check fails
        // again. Nothing in the round says synced.
        side.tip.store(180, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(1, Ordering::SeqCst);
        assert!(spv.pump(&watch).is_err(), "the re-check is cut again");
        assert_eq!(growth_floor_key(&fx), Some(100));
        sums.push(fx.count(UNSPENT_SUM));
        let syncs = x52a_syncs(&mut rx);
        assert!(!syncs.is_empty(), "the new tip is reported");
        assert!(
            syncs.iter().all(|p| p.phase != SyncPhase::SteadyState),
            "no SteadyState while the floor stands: {syncs:?}"
        );

        // Round C: the re-check completes.
        side.fail_on_batch.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the round completes");
        sums.push(fx.count(UNSPENT_SUM));
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(
            syncs.last().map(|p| p.phase),
            Some(SyncPhase::SteadyState),
            "settled once the re-check is done: {syncs:?}"
        );
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(sums, vec![0, 100_000, 100_000, 300_000]);

        // P6-X69e (X69-d1 L1): a new block, nothing else. The round's `Tip`
        // left the slot at `CatchUp`; its end says settled again.
        side.tip.store(181, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(181));
        spv.pump(&watch).expect("a one-block round completes");
        assert_eq!(fx.scanned_height(), Some(181));
        assert_eq!(spv_scan_state(), Some(ScanState::Settled));
    }

    /// T8. Convergence: receives, a spend with change and a spend without.
    /// The first start is exactly ONE main pass and ONE re-check pass over
    /// the range (every coin the pass booked is a watch gain), the marker
    /// stays at the tip all through the re-check, and the second start
    /// asks only for blocks above the tip. Before P6-X69 every growth
    /// started the range again as a first scan, up to 8 times.
    #[test]
    fn x69_t8_one_main_pass_one_recheck_then_only_new_blocks() {
        let fx = Fixture::new("x69-t8");
        let third = Hash160::from_stored([0x99; 20]);
        let recv_a = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let recv_b = tx(&[], &[(fx.hash(false, 1), 200_000)], 2);
        let spend_a = tx(
            &[OutPoint {
                txid: recv_a.txid(),
                vout: 0,
            }],
            &[(third, 30_000), (fx.hash(true, 0), 60_000)],
            3,
        );
        let spend_b = tx(
            &[OutPoint {
                txid: recv_b.txid(),
                vout: 0,
            }],
            &[(third, 190_000)],
            4,
        );
        let mut txs = BTreeMap::new();
        txs.insert(10, vec![recv_a]);
        txs.insert(30, vec![recv_b]);
        txs.insert(50, vec![spend_a]);
        txs.insert(70, vec![spend_b]);
        let side = Arc::new(ScriptSide::new(100, 20, txs));
        let seen = x69_record(&fx, &side);
        let watch = RtWatch::new(fx.rt.clone(), false);
        fx.spv(side.clone())
            .startup(&watch)
            .expect("the first start completes");
        let first = seen.lock().expect("seen lock").clone();
        let starts: Vec<u64> = first.iter().map(|a| a.start).collect();
        assert_eq!(
            starts,
            vec![1, 21, 41, 61, 81, 1, 21, 41, 61, 81],
            "one main pass, then one re-check pass"
        );
        assert!(
            first[5..].iter().all(|a| a.marker == Some(100)),
            "the marker stays at the tip through the re-check: {first:?}"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 4);
        assert_eq!(fx.count(UNSPENT_SUM), 60_000, "the change coin is left");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(x69_cursor(&fx), None);

        fx.spv(side.clone())
            .startup(&watch)
            .expect("the second start completes");
        let seen = seen.lock().expect("seen lock").clone();
        let again: Vec<u64> = seen[first.len()..].iter().map(|a| a.start).collect();
        assert_eq!(again, vec![101], "the second start scans only new blocks");
        assert_eq!(fx.count(UNSPENT_SUM), 60_000);
    }

    // ---- P6-X52a ----
    // The follow-ups of the two P6-X34-d1 reviews: the pump's coverage
    // gate, its hold, and what the round tells the screen.

    /// A runtime on the fixture's wallet whose events the test reads;
    /// with `chain_dir`, the runtime reads that header store's base.
    fn x52a_spv(
        fx: &Fixture,
        side: Arc<dyn SpvSide>,
        chain_dir: Option<&Path>,
    ) -> (SpvRuntime, broadcast::Receiver<Event>) {
        let (tx, rx) = broadcast::channel::<Event>(1024);
        let ledger = Ledger::open(&fx.path, Params::REGTEST).expect("ledger opens");
        let spv = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            tx,
            Box::new(|| 1_000_000),
            Some(ledger),
        )
        .with_wallet_db(Some(fx.path.clone()));
        let spv = match chain_dir {
            Some(dir) => spv.with_chain_dir(dir.to_path_buf()),
            None => spv,
        };
        (spv, rx)
    }

    /// Every `Sync` sent since the last call.
    fn x52a_syncs(rx: &mut broadcast::Receiver<Event>) -> Vec<SyncProgress> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::Sync(p) = ev {
                out.push(p);
            }
        }
        out
    }

    fn x52a_tip(height: u64) -> SpvEvent {
        SpvEvent::Tip {
            height,
            hash: Hash256::of(&height.to_le_bytes()),
            pow_verified_through: height,
            chainlocked_height: None,
            agreed: true,
        }
    }

    /// A real header store in `<fixture dir>/<tag>` holding `base..=top`
    /// (synthetic headers; the store checks the prev links only).
    fn x52a_store(fx: &Fixture, tag: &str, base: u64, top: u64) -> PathBuf {
        use rl_primitives::block::BlockHash;
        let dir = fx.dir.join(tag);
        std::fs::create_dir_all(&dir).expect("store dir");
        let mut store = Store::open_cold(&dir, base).expect("store opens cold");
        let mut prev = BlockHash::ZERO;
        for h in base..=top {
            let header = BlockHeader {
                version: 4,
                prev_block: prev,
                merkle_root: Hash256::of(&h.to_le_bytes()),
                time: 1_700_000_000,
                bits: 0x2000_1fff,
                nonce: h as u32,
            };
            prev = header.hash();
            store.append(&header).expect("append links");
        }
        store.close().expect("store flushes");
        dir
    }

    /// A wallet that does not exist for the runtime until `open` is set:
    /// the restore or import made while the app runs.
    struct X52aLateWallet {
        inner: RtWatch,
        open: AtomicBool,
    }

    impl X52aLateWallet {
        fn new(fx: &Fixture) -> Self {
            Self {
                inner: RtWatch::new(fx.rt.clone(), false),
                open: AtomicBool::new(false),
            }
        }
    }

    impl WalletWatch for X52aLateWallet {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            if self.open.load(Ordering::SeqCst) {
                self.inner.watch()
            } else {
                Ok(WatchSet::default())
            }
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            self.inner.mark_paid(hash)
        }

        fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
            self.inner.mark_paid_floored(hash, floor)
        }
    }

    /// Item 1 (X34 reviews L-C3 / A-C1). A fork follow cut the header
    /// store to the fork (150) and its pass ended before the new branch
    /// was stored, so the side's `covers` is false above 150. The fork
    /// rescan starts at 151, above the store's base (50): it is not held
    /// and the round does not report "history below 50 not scanned yet".
    /// Before, `!covers(151)` alone read as "below the stored headers".
    #[test]
    fn x52a_fork_rescan_above_the_store_tip_is_not_held() {
        let fx = Fixture::new("x52a-above-tip");
        let chain = x52a_store(&fx, "chain", 50, 150);
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), Some(&chain));
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(spv.store_base(), Some(50), "the runtime reads the store");
        side.store_base.store(50, Ordering::SeqCst);

        // The chain grows to 160 and is scanned.
        side.tip.store(160, Ordering::SeqCst);
        side.tail.lock().expect("tail lock").push(x52a_tip(160));
        spv.pump(&watch).expect("the quiet round completes");
        assert_eq!(fx.scanned_height(), Some(160));

        // The fork at 150: the store ends there for now.
        side.store_tip.store(150, Ordering::SeqCst);
        side.tip.store(150, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(150);
        x52a_syncs(&mut rx);
        spv.pump(&watch).expect("the fork round completes");
        assert_eq!(
            spv.uncovered_below, None,
            "a start above the store's base is not held"
        );
        assert!(!spv.pump_uncovered);
        assert!(
            x52a_syncs(&mut rx)
                .iter()
                .all(|p| p.uncovered_below.is_none()),
            "no Sync of the fork round says incomplete"
        );
        assert_eq!(fx.scanned_height(), Some(150), "the marker is at the fork");

        // The new branch is stored: its payment is booked.
        side.txs.lock().expect("txs lock").insert(155, vec![pay]);
        side.store_tip.store(u64::MAX, Ordering::SeqCst);
        side.tip.store(165, Ordering::SeqCst);
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(165));
    }

    /// Item 3 (X34 review A-C2). A resume point below the stored headers
    /// is held; then the side's header pass extends the store INSIDE its
    /// round, before its scan step. That round's batches come from the
    /// real start: they are booked once and the marker moves, in the same
    /// round. Before, the hold was decided before the side ran, the
    /// batches were dropped and the next round scanned the range again.
    #[test]
    fn x52a_extension_round_books_its_batches_once() {
        let fx = Fixture::new("x52a-extension-round");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));

        // The chain grows to 160 while the store's base moves above the
        // resume point (a round without a scan step brings the new tip).
        side.txs.lock().expect("txs lock").insert(120, vec![pay]);
        side.tip.store(160, Ordering::SeqCst);
        side.tail.lock().expect("tail lock").push(x52a_tip(160));
        side.store_base.store(110, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        spv.pump(&watch).expect("the tip round completes");
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the held round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);
        assert_eq!(
            fx.scanned_height(),
            Some(100),
            "a held round moves no marker"
        );
        assert!(spv.uncovered_below.is_some());

        side.extend_in_round.store(true, Ordering::SeqCst);
        x52a_syncs(&mut rx);
        spv.pump(&watch).expect("the extension round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the extension round's batch is booked"
        );
        assert_eq!(
            fx.scanned_height(),
            Some(160),
            "the marker moves in the extension round: no second scan"
        );
        assert_eq!(spv.uncovered_below, None);
        // The round says the hold is over (the payment grew the window, so
        // the growth pass's own batch Sync follows it).
        let syncs = x52a_syncs(&mut rx);
        assert!(
            syncs.iter().any(|p| p.phase == SyncPhase::SteadyState
                && p.height == 160
                && p.uncovered_below.is_none()),
            "{syncs:?}"
        );
        assert_eq!(syncs.last().and_then(|p| p.uncovered_below), None);

        spv.pump(&watch).expect("a quiet round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1, "once");
        assert_eq!(fx.scanned_height(), Some(160));
    }

    /// Item 4 (X34 review A-C3). A wallet appears while the app runs, and
    /// its first round brings a `Tip` in the head. The restore screen
    /// settles on the first Sync at its target height, so that `Tip` must
    /// not say `SteadyState tip/tip` before the appear scan has spoken: it
    /// says `Scanning` from 0. The round after it is a normal one again.
    #[test]
    fn x52a_appeared_wallet_first_round_tip_is_not_steady() {
        let fx = Fixture::new("x52a-appear-tip");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![pay]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        assert_eq!(fx.scanned_height(), None);

        wallet.open.store(true, Ordering::SeqCst);
        side.tip.store(101, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(101));
        x52a_syncs(&mut rx);
        spv.pump(&wallet).expect("the appear round completes");
        let syncs = x52a_syncs(&mut rx);
        let first = syncs.first().expect("the Tip sends a Sync");
        assert_eq!(
            (first.phase, first.height, first.target_height),
            (SyncPhase::Scanning, 0, 101),
            "the Tip of the appear round reports a scan that has not started"
        );
        // P6-X69: the round's scan and its re-check both finish, so the
        // round ends settled and says so, as its LAST line and only there.
        let (last, before) = syncs.split_last().expect("the appear scan reports");
        assert!(
            before.iter().all(|p| p.phase != SyncPhase::SteadyState),
            "no SteadyState before the appear round's scan has ended: {syncs:?}"
        );
        assert_eq!(
            (last.phase, last.height, last.target_height),
            (SyncPhase::SteadyState, 101, 101),
            "{syncs:?}"
        );
        let top = before.last().expect("the scan's top line");
        assert_eq!((top.height, top.target_height), (101, 101));
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(101));
        assert!(!spv.appear_round, "cleared at the round's end");

        // The next round: the wallet is adopted, a Tip is a Tip.
        side.tip.store(102, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(102));
        spv.pump(&wallet).expect("the next round completes");
        let syncs = x52a_syncs(&mut rx);
        let first = syncs.first().expect("the Tip sends a Sync");
        assert_eq!(
            (first.phase, first.height, first.target_height),
            (SyncPhase::SteadyState, 102, 102)
        );
        assert_eq!(fx.scanned_height(), Some(102));
    }

    /// Item 4, the other side: a wallet that was there at the start gets
    /// `SteadyState` for a head `Tip` in its first round, as before.
    #[test]
    fn x52a_tip_stays_steady_for_a_wallet_present_at_start() {
        let fx = Fixture::new("x52a-present-tip");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        side.tip.store(101, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(101));
        x52a_syncs(&mut rx);
        spv.pump(&watch).expect("the first round completes");
        let syncs = x52a_syncs(&mut rx);
        assert!(!syncs.is_empty(), "the Tip sends a Sync");
        assert!(
            syncs
                .iter()
                .all(|p| p.phase == SyncPhase::SteadyState && p.height == 101),
            "{syncs:?}"
        );
    }

    /// Item 5 (X34 review L-C5). The hold clears in a round whose scan
    /// step fell short (no batch), so that round says `Scanning`. The next
    /// round's batch reaches the tip with no new block: it says so with
    /// one `SteadyState`. Before, nothing was sent until the next `Tip`
    /// and the pill stayed on "scanning".
    #[test]
    fn x52a_hold_clear_with_a_short_scan_reports_the_catch_up() {
        let fx = Fixture::new("x52a-short-scan");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");

        // The chain grows to 160 while the store's base moves above the
        // resume point (a round without a scan step brings the new tip).
        side.tip.store(160, Ordering::SeqCst);
        side.tail.lock().expect("tail lock").push(x52a_tip(160));
        side.store_base.store(110, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        spv.pump(&watch).expect("the tip round completes");
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the held round completes");
        assert!(spv.uncovered_below.is_some());

        // Covered, but this round's scan step fails before its first batch.
        side.store_base.store(0, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        x52a_syncs(&mut rx);
        spv.pump(&watch).expect("the clearing round completes");
        let syncs = x52a_syncs(&mut rx);
        let last = syncs.last().expect("the clearing round sends a Sync");
        assert_eq!(
            (last.phase, last.height, last.target_height),
            (SyncPhase::Scanning, 100, 160)
        );
        assert_eq!(last.uncovered_below, None);
        assert_eq!(fx.scanned_height(), Some(100));

        // The scan step works again: one Sync says the scan caught up.
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the catch-up round completes");
        assert_eq!(fx.scanned_height(), Some(160));
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(syncs.len(), 1, "one Sync: {syncs:?}");
        assert_eq!(
            (
                syncs[0].phase,
                syncs[0].height,
                syncs[0].target_height,
                syncs[0].uncovered_below
            ),
            (SyncPhase::SteadyState, 160, 160, None)
        );

        // And only once: a quiet round sends nothing.
        spv.pump(&watch).expect("a quiet round completes");
        assert!(x52a_syncs(&mut rx).is_empty());
    }

    /// Item 6 (X34 review A-C4). A followed-fork note that does not parse
    /// lowers the tip to 0 and its rewind cannot be written, so the round
    /// stops before any hold is taken. The next round writes the rewind
    /// and measures a start of 1 against a tip of 0. The store's base is
    /// 50: the start is below it and is held, although it is "past the
    /// tip". Before, that shortcut let the scan from 1 through (safe only
    /// because the live scan refuses such a start).
    #[test]
    fn x52a_start_below_the_base_is_held_when_the_tip_was_lowered() {
        let fx = Fixture::new("x52a-lowered-tip");
        let chain = x52a_store(&fx, "chain", 50, 100);
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, _rx) = x52a_spv(&fx, side.clone(), Some(&chain));
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.store_base(), Some(50));

        side.txs.lock().expect("txs lock").insert(70, vec![pay]);
        side.store_base.store(50, Ordering::SeqCst);
        fx.db()
            .settings_set(rl_spv::live::FORK_FOLLOWED_SETTING, "corrupt")
            .expect("the damaged note");
        fx.db()
            .conn()
            .execute_batch(
                "CREATE TRIGGER norewind BEFORE INSERT ON settings
                 WHEN NEW.key = 'scanned_height' AND CAST(NEW.value AS INTEGER) < 100
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger installs");
        let err = spv
            .pump(&watch)
            .expect_err("the failed rewind stops the round");
        assert!(matches!(err, CoreError::Io(_)), "a typed error: {err:?}");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.tip.height, 0, "the Reorg lowered the tip");
        assert_eq!(spv.uncovered_top, 0, "no hold was taken");
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER norewind;")
            .expect("trigger drops");

        for round in 1..=2 {
            spv.pump(&watch).expect("a held round completes");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                0,
                "round {round}: no scan from 1 below the stored headers"
            );
            assert_eq!(
                fx.scanned_height(),
                Some(0),
                "round {round}: the marker stays at the rollback point"
            );
            assert_eq!(
                spv.uncovered_below,
                Some(50),
                "round {round}: the gap is reported"
            );
        }

        side.store_base.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the payment is booked by the scan from 1"
        );
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.uncovered_below, None);
    }

    /// Item 8 (both X34 reviews). A wallet that appeared mid-run is held
    /// below the stored headers (base 50, its scan starts at 1). A `Reorg`
    /// and then a lowered tip arrive while it is held: neither writes a
    /// resume point for a wallet that has none (a marker at the fork would
    /// skip everything below it). Once the store covers the start the
    /// wallet is scanned from 1 and the payment at 30 is booked.
    #[test]
    fn x52a_reorg_while_an_appeared_wallet_is_held_leaves_the_marker_unset() {
        let fx = Fixture::new("x52a-held-reorg");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(30, vec![pay]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        assert_eq!(fx.scanned_height(), None);

        wallet.open.store(true, Ordering::SeqCst);
        side.store_base.store(50, Ordering::SeqCst);
        let held = |spv: &SpvRuntime, what: &str| {
            assert_eq!(fx.scanned_height(), None, "{what}: no resume point");
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM transactions"),
                0,
                "{what}: nothing is scanned"
            );
            assert!(spv.uncovered_below.is_some(), "{what}: the gap is reported");
            assert!(spv.watch().is_empty(), "{what}: the wallet is not adopted");
        };
        spv.pump(&wallet).expect("the held round completes");
        held(&spv, "held");

        *side.reorg.lock().expect("reorg lock") = Some(80);
        spv.pump(&wallet).expect("the fork round completes");
        assert_eq!(spv.tip.height, 80, "the Reorg lowered the tip");
        held(&spv, "after the Reorg");

        side.tip.store(70, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(70));
        x52a_syncs(&mut rx);
        spv.pump(&wallet).expect("the lowered-tip round completes");
        assert_eq!(spv.tip.height, 70);
        held(&spv, "after the lowered tip");
        assert!(
            x52a_syncs(&mut rx)
                .iter()
                .all(|p| p.phase == SyncPhase::Scanning && p.uncovered_below.is_some()),
            "a held round never reports synced"
        );

        side.store_base.store(0, Ordering::SeqCst);
        side.tip.store(100, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(100));
        spv.pump(&wallet).expect("the covered round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the scan from 1 books the payment at 30"
        );
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.uncovered_below, None);
    }

    // ---- P6-X45b ----
    // The lows of the P6-X45 and P6-X52a delta reviews.

    /// Item 2 (X45 review C3). A `Reorg` with no `Tip` after it lowers the
    /// PoW frontier with the tip. `finality_recovered` writes the runtime's
    /// frontier back to the ledger, and no new `Tip` comes before the next
    /// block: before, that put the ledger's frontier back above the fork
    /// (rows of the new branch could then read Final by depth too early).
    #[test]
    fn x45b_reorg_lowers_the_pow_frontier_with_the_tip() {
        let fx = Fixture::new("x45b-reorg-frontier");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, _rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(spv.tip.pow_verified_through, 100);
        let stored = |fx: &Fixture| {
            fx.db()
                .settings_get("ledger.pow_verified_through")
                .expect("settings read")
        };
        assert_eq!(stored(&fx), Some("100".into()));

        *side.reorg.lock().expect("reorg lock") = Some(95);
        spv.pump(&watch).expect("the fork round completes");
        assert_eq!(
            (spv.tip.height, spv.tip.pow_verified_through),
            (95, 95),
            "the Reorg lowered the tip and the frontier"
        );
        assert_eq!(stored(&fx), Some("95".into()), "the ledger's own clamp");

        // The finality chain recovers before the next block.
        spv.finality_recovered(ClPhase {
            chainlocked_height: None,
            live: false,
        })
        .expect("the recovery books its tip");
        assert_eq!(
            stored(&fx),
            Some("95".into()),
            "the recovery does not put the frontier back above the fork"
        );
    }

    /// Item 7a (X52a review C3). The hold clears in a round that also
    /// brings a fork, and whose scan step fell short: the clear says
    /// `Scanning`, then the fork rescan moves the marker to the tip. That
    /// round says `SteadyState` itself. Before, nothing was sent after the
    /// `Scanning` until the next block (no later batch moves the marker).
    #[test]
    fn x45b_hold_cleared_in_a_fork_round_reports_the_rescan() {
        let fx = Fixture::new("x45b-fork-clear");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");

        // As in `x52a_hold_clear_with_a_short_scan_reports_the_catch_up`:
        // the chain grows to 160 and the store's base moves above the
        // resume point.
        side.tip.store(160, Ordering::SeqCst);
        side.tail.lock().expect("tail lock").push(x52a_tip(160));
        side.store_base.store(110, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        spv.pump(&watch).expect("the tip round completes");
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the held round completes");
        assert!(spv.uncovered_below.is_some());
        assert_eq!(fx.scanned_height(), Some(100));

        // Covered, in a round with a fork at 150 and no scan batch.
        side.store_base.store(0, Ordering::SeqCst);
        side.no_scan.store(true, Ordering::SeqCst);
        side.tip.store(150, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(150);
        x52a_syncs(&mut rx);
        spv.pump(&watch).expect("the clearing fork round completes");
        assert_eq!(spv.tip.height, 150);
        assert_eq!(fx.scanned_height(), Some(150), "the fork rescan ran");
        assert_eq!(spv.uncovered_below, None);
        let syncs = x52a_syncs(&mut rx);
        assert!(
            syncs.iter().any(|p| p.phase == SyncPhase::Scanning
                && (p.height, p.target_height) == (100, 150)
                && p.uncovered_below.is_none()),
            "the clear says the scan is behind: {syncs:?}"
        );
        let last = syncs.last().expect("the round sends a Sync");
        assert_eq!(
            (
                last.phase,
                last.height,
                last.target_height,
                last.uncovered_below
            ),
            (SyncPhase::SteadyState, 150, 150, None),
            "the fork rescan says it caught up: {syncs:?}"
        );
        assert!(!spv.scan_sync_owed, "paid");

        // And only once: a quiet round sends nothing.
        side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("a quiet round completes");
        assert!(x52a_syncs(&mut rx).is_empty());
    }

    /// Item 7b (X52a review C3). A wallet appears in a round that brings a
    /// `Tip` (which says `Scanning 0/tip`), and the appear scan's first
    /// batch fails. The side's scan step finishes the scan in the next
    /// round; that round says `SteadyState` once. Before, it sent nothing
    /// and the pill stayed on "scanning" until the next block.
    #[test]
    fn x45b_appeared_wallet_whose_first_batch_fails_reports_the_catch_up() {
        let fx = Fixture::new("x45b-appear-fail");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        assert_eq!(fx.scanned_height(), None);

        wallet.open.store(true, Ordering::SeqCst);
        side.tip.store(101, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(101));
        side.fail_scans.store(1, Ordering::SeqCst);
        x52a_syncs(&mut rx);
        spv.pump(&wallet)
            .expect_err("the appear scan's first batch fails");
        let syncs = x52a_syncs(&mut rx);
        let last = syncs.last().expect("the Tip sends a Sync");
        assert_eq!(
            (last.phase, last.height, last.target_height),
            (SyncPhase::Scanning, 0, 101),
            "the failed round leaves the Tip's scan report: {syncs:?}"
        );
        assert!(
            fx.scanned_height().is_some_and(|h| h < 101),
            "the scan has a marker to go on from"
        );

        // The side's scan step finishes the scan: one Sync says so.
        spv.pump(&wallet).expect("the catch-up round completes");
        assert_eq!(fx.scanned_height(), Some(101));
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(syncs.len(), 1, "one Sync: {syncs:?}");
        assert_eq!(
            (syncs[0].phase, syncs[0].height, syncs[0].target_height),
            (SyncPhase::SteadyState, 101, 101)
        );

        // And only once: a quiet round sends nothing.
        spv.pump(&wallet).expect("a quiet round completes");
        assert!(x52a_syncs(&mut rx).is_empty());
    }

    /// P6-X77-f1 (round 2, C2): the saved first-scan flag of a restored
    /// wallet, as the wallet file holds it.
    fn x77_flag(fx: &Fixture) -> Option<String> {
        WalletDb::open(&fx.path)
            .expect("wallet db opens")
            .settings_get(crate::send::FIRST_SCAN_PENDING_KEY)
            .expect("settings read")
    }

    fn x77_set_flag(fx: &Fixture, value: &str) {
        WalletDb::open(&fx.path)
            .expect("wallet db opens")
            .settings_set(crate::send::FIRST_SCAN_PENDING_KEY, value)
            .expect("settings write");
    }

    /// P6-X77-f1 (round 2, C2): the round whose scan step brings the marker
    /// to the tip clears the first-scan flag, though it owes no report (a
    /// Fast restore from a server a block behind, a lifted withheld cap).
    /// A value no writer produces refuses sends like `"1"`, and is cleared
    /// the same way. Red when only `emit_steady` clears it.
    #[test]
    fn x77_the_round_that_reaches_the_tip_clears_the_first_scan_flag() {
        for value in ["1", "2"] {
            let fx = Fixture::new("x77-reach");
            let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
            let watch = RtWatch::new(fx.rt.clone(), false);
            let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
            spv.startup(&watch).expect("the startup completes");
            x77_set_flag(&fx, value);
            set_first_scan_pending(true);

            // The tip moves on; this round's scan step is empty.
            side.tip.store(101, Ordering::SeqCst);
            side.head.lock().expect("head lock").push(x52a_tip(101));
            side.no_scan.store(true, Ordering::SeqCst);
            spv.pump(&watch).expect("the short round completes");
            assert_eq!(fx.scanned_height(), Some(100));
            assert_eq!(x77_flag(&fx).as_deref(), Some(value), "behind the tip");
            assert!(spv_first_scan_pending(), "the screens still say so");

            // The quiet round that reads the block.
            side.no_scan.store(false, Ordering::SeqCst);
            spv.pump(&watch).expect("the catch-up round completes");
            assert_eq!(fx.scanned_height(), Some(101));
            assert_eq!(x77_flag(&fx).as_deref(), Some("0"), "at the tip");
            assert!(!spv_first_scan_pending(), "and no longer");
            x52a_syncs(&mut rx);

            // And from the same round's own `Tip` too.
            x77_set_flag(&fx, value);
            side.tip.store(102, Ordering::SeqCst);
            side.head.lock().expect("head lock").push(x52a_tip(102));
            spv.pump(&watch).expect("the tip round completes");
            assert_eq!(fx.scanned_height(), Some(102));
            assert_eq!(x77_flag(&fx).as_deref(), Some("0"), "a one-block round");
            assert_eq!(x52a_syncs(&mut rx).len(), 1, "no extra report");
        }
    }

    /// P6-X77-f1 (round 2, C2): an in-app restore whose first scan finds
    /// nothing to widen (an empty wallet, a spent key) clears the flag in
    /// its own round. Red when only `emit_steady` clears it.
    #[test]
    fn x77_an_appear_scan_that_ends_clears_the_first_scan_flag() {
        let fx = Fixture::new("x77-appear");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, _rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        x77_set_flag(&fx, "1");
        wallet.open.store(true, Ordering::SeqCst);
        side.tip.store(101, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(101));
        spv.pump(&wallet).expect("the appear round completes");
        assert_eq!(fx.scanned_height(), Some(101));
        assert_eq!(x77_flag(&fx).as_deref(), Some("0"));
    }

    /// P6-X69f (X77-f1 review F2): the first-scan flag stays while a round left
    /// part of the scan uncovered, and while no tip is known (a damaged
    /// followed-fork note books a reorg to 0: marker 0 is at that tip).
    #[test]
    fn x69f_an_uncovered_round_or_no_tip_is_not_settled() {
        let fx = Fixture::new("x69f-unsettled");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, _rx) = x52a_spv(&fx, side, None);
        spv.startup(&watch).expect("the startup completes");
        x77_set_flag(&fx, "1");

        spv.pump_uncovered = true;
        assert!(!spv.note_settled(), "a range is not covered");
        spv.pump_uncovered = false;
        spv.tip.height = 0;
        assert!(!spv.note_settled(), "no tip is known");
        assert_eq!(x77_flag(&fx).as_deref(), Some("1"));

        spv.tip.height = 100;
        assert!(spv.note_settled());
        assert_eq!(x77_flag(&fx).as_deref(), Some("0"));
    }

    /// P6-X69f (X69c review C2): the slot's word for an unsettled scan.
    #[test]
    fn x69f_an_unsettled_scan_is_named_by_what_it_owes() {
        let fx = Fixture::new("x69f-states");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, _rx) = x52a_spv(&fx, side, None);
        spv.startup(&watch).expect("the startup completes");
        spv.rollback_scanned_height(40).expect("marker write");
        assert_eq!(spv.unsettled_state(), ScanState::CatchUp, "created");
        x77_set_flag(&fx, "1");
        assert_eq!(spv.unsettled_state(), ScanState::Initial, "a first scan");
        spv.note_growth_floor(10).expect("floor write");
        assert_eq!(spv.unsettled_state(), ScanState::Recheck);
        spv.clear_growth_floor().expect("floor clear");
        spv.persist_scanned_height(100);
        assert_eq!(spv.unsettled_state(), ScanState::CatchUp, "at the tip");
        spv.pending_growth_floor = Some(10);
        assert_eq!(spv.unsettled_state(), ScanState::Recheck, "a held floor");
    }

    /// A [`PumpSide`] whose startup mempool phase reports `seen`; with
    /// `not_done` its next scan batch says it left something.
    struct SeenSide {
        inner: PumpSide,
        seen: Vec<RawTx>,
        not_done: AtomicBool,
    }

    impl SpvSide for SeenSide {
        fn headers(&self) -> Result<HeaderPhase, SpvError> {
            self.inner.headers()
        }

        fn sml(&self, tip: u64) -> Result<u64, SpvError> {
            self.inner.sml(tip)
        }

        fn sporks(&self) -> Result<(), SpvError> {
            self.inner.sporks()
        }

        fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
            self.inner.chainlock(tip)
        }

        fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
            self.inner.scan(watch, start)
        }

        fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
            let mut batch = self.inner.scan_batch(watch, start)?;
            batch.done &= !self.not_done.swap(false, Ordering::SeqCst);
            Ok(batch)
        }

        fn covers(&self, height: u64) -> bool {
            self.inner.covers(height)
        }

        fn mempool(&self) -> Result<MempoolPhase, SpvError> {
            let seen = self.seen.iter().map(|tx| {
                let __x162 = tx.clone();
                SpvEvent::Seen {
                    txid: __x162.txid(),
                    tx: __x162,
                    peers: 2,
                }
            });
            Ok(MempoolPhase {
                events: seen.collect(),
            })
        }

        fn pump(&self) -> Vec<SpvEvent> {
            self.inner.pump()
        }

        fn pump_round(&self) -> PumpRound {
            self.inner.pump_round()
        }

        fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
            self.inner.extend_watch(watch)
        }
    }

    /// P6-X69f (X93 review F4): the startup's mempool look finds a payment to
    /// an address of the window that has no row (a restore has none for it).
    /// It is recorded, as a round records it, and the window it widens is
    /// handed to the side; nothing is left owed.
    #[test]
    fn x69f_the_startup_mempool_records_a_payment_without_a_row() {
        let fx = Fixture::new("x69f-mempool");
        let pay = tx(&[], &[(fx.hash(false, 3), 100_000)], 1);
        let side = Arc::new(SeenSide {
            inner: PumpSide::new(&fx.path, 100, BTreeMap::new()),
            seen: vec![pay.clone()],
            not_done: AtomicBool::new(false),
        });
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        assert!(spv.has_tx_row(&pay.txid()), "the payment is recorded");
        let wider = fx.hash_beyond(51);
        assert!(spv.watch().hash160s.contains(&wider), "the window moved on");
        let handed = side.inner.extends.lock().expect("extends lock");
        assert!(handed.iter().any(|(_, w)| w.hash160s.contains(&wider)));
        assert_eq!(growth_floor_key(&fx), None, "nothing is owed");
        let syncs = x52a_syncs(&mut rx);
        let last = syncs.last().expect("the startup reports");
        assert_eq!((last.phase, last.height), (SyncPhase::SteadyState, 100));
    }

    /// P6-X98 (X69f review C2): the same find while the first scan is still
    /// marked pending, as it is in a restore's first start, with no stored
    /// headers a birthday resolves against. The pass that just ended covered
    /// the whole range, so nothing is checked again and the scan settles.
    #[test]
    fn x98_c2_a_pending_payment_after_a_first_scan_checks_nothing_again() {
        let fx = Fixture::new("x98-c2");
        x77_set_flag(&fx, "1");
        let pay = tx(&[], &[(fx.hash(false, 3), 100_000)], 1);
        let side = Arc::new(SeenSide {
            inner: PumpSide::new(&fx.path, 100, BTreeMap::new()),
            seen: vec![pay.clone()],
            not_done: AtomicBool::new(false),
        });
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, _rx) = x52a_spv(&fx, side, None);
        reset_sync_counters();
        spv.startup(&watch).expect("the startup completes");
        assert!(spv.has_tx_row(&pay.txid()), "the payment is recorded");
        assert!(spv.watch().hash160s.contains(&fx.hash_beyond(51)));
        assert_eq!(sync_counters().passes, 1, "no check from block 1");
        assert_eq!(growth_floor_key(&fx), None, "nothing is owed");
        assert_eq!(x77_flag(&fx).as_deref(), Some("0"), "Send is free");
    }

    /// P6-X98 (X69f review C4): the state a start's scan runs under. A settled
    /// wallet that reopens with a gap adds new blocks, a first scan that was
    /// cut is still the first scan, and a floor a cut left is a re-check.
    #[test]
    fn x98_c4_a_start_is_named_by_what_its_scan_is() {
        for (flag, marker, want) in [
            (Some("0"), Some("90"), ScanState::CatchUp),
            (None, Some("90"), ScanState::CatchUp),
            (Some("1"), Some("40"), ScanState::Initial),
            (Some("1"), None, ScanState::Initial),
        ] {
            let fx = Fixture::new("x98-c4");
            if let Some(flag) = flag {
                x77_set_flag(&fx, flag);
            }
            if let Some(marker) = marker {
                fx.db()
                    .settings_set("scanned_height", marker)
                    .expect("write");
            }
            let side = Arc::new(ScriptSide::new(100, 20, BTreeMap::new()));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let out = seen.clone();
            *side.hook.lock().expect("hook lock") = Some(Box::new(move |_| {
                out.lock().expect("seen lock").push(spv_scan_state());
            }));
            let watch = RtWatch::new(fx.rt.clone(), false);
            fx.spv(side).startup(&watch).expect("the start completes");
            let seen = seen.lock().expect("seen lock").clone();
            assert!(!seen.is_empty());
            assert!(
                seen.iter().all(|s| *s == Some(want)),
                "{flag:?} {marker:?}: {seen:?}"
            );
            assert_eq!(spv_scan_state(), Some(ScanState::Settled));
        }
    }

    /// P6-X69f: a batch that read to the tip but left something (a peer's cap)
    /// is not reported as "Scanning tip of tip", at a start or for a wallet
    /// that appears; only the pass end is.
    #[test]
    fn x69f_an_unfinished_batch_at_the_tip_is_not_reported_as_the_end() {
        for appears in [false, true] {
            let fx = Fixture::new("x69f-not-done");
            let side = Arc::new(SeenSide {
                inner: PumpSide::new(&fx.path, 100, BTreeMap::new()),
                seen: Vec::new(),
                not_done: AtomicBool::new(true),
            });
            let wallet = X52aLateWallet::new(&fx);
            wallet.open.store(!appears, Ordering::SeqCst);
            let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
            spv.startup(&wallet).expect("the startup completes");
            wallet.open.store(true, Ordering::SeqCst);
            spv.pump(&wallet).expect("the round completes");
            assert!(!side.not_done.load(Ordering::SeqCst), "the batch ran");
            let syncs = x52a_syncs(&mut rx);
            let ends = (syncs.iter())
                .filter(|p| p.phase == SyncPhase::Scanning)
                .filter(|p| (p.height, p.target_height) == (100, 100))
                .count();
            assert_eq!(ends, 1, "appears {appears}: {syncs:?}");
        }
    }

    /// P6-X69f (A7 review N1): a catch-up that panics puts the runtime back,
    /// so `ensure_spv` does not build a second one.
    #[test]
    fn x69f_a_panic_in_the_catch_up_puts_the_runtime_back() {
        let fx = Fixture::new("x69f-catchup-panic");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        fx.rt.lock().expect("runtime lock").spv = Some(fx.spv(side));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut rt = fx.rt.lock().expect("runtime lock");
            catch_up_held(&mut rt, |_, held| -> Result<(), CoreError> {
                held.with(|_| panic!("injected: a panic in the catch-up"))
            })
        }));
        assert!(unwound.is_err(), "the panic goes on unwinding");
        let rt = fx.rt.lock().unwrap_or_else(|p| p.into_inner());
        assert!(rt.spv.is_some(), "the runtime was put back");
    }

    /// P6-X123: the step says what the full-block pass reads while it reads
    /// it, and is gone when the pass ends (the first-scan screens wait for
    /// that).
    #[test]
    fn the_step_line_names_the_blocks() {
        let line = "reading 2,638 blocks for futures and assets";
        assert_eq!(hidden_step_line(2_638), line);
        assert_eq!(
            hidden_step_line(1),
            "reading 1 block for futures and assets"
        );

        struct Steps(Mutex<Vec<Option<String>>>);
        impl HiddenBlockFetcher for Steps {
            fn fetch<'a>(
                &'a self,
                _hash: Hash256,
            ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>>
            {
                Box::pin(async move {
                    self.0.lock().expect("steps lock").push(spv_sync_step());
                    Err(HiddenFetchError {
                        endpoint: "none".to_owned(),
                        reason: "not served".to_owned(),
                    })
                })
            }
        }
        let _guard = crate::core::test_guard();
        let fx = Fixture::new("x123-step");
        let chain = x52a_store(&fx, "chain", 0, 100);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let steps = Arc::new(Steps(Mutex::new(Vec::new())));
        let (spv, _rx) = x52a_spv(&fx, side, Some(&chain));
        let mut spv = spv.with_hidden_fetcher(Some(steps.clone()));
        spv.startup(&RtWatch::new(fx.rt.clone(), false))
            .expect("the startup completes");
        let cfg = fx.rt.lock().expect("runtime lock").cfg.clone();
        let core = crate::api::Core::start(cfg).expect("the core starts");
        crate::core::with_runtime(|rt| {
            rt.spv = Some(spv);
            Ok(())
        })
        .expect("the runtime is in the slot");
        let confirmed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime")
            .block_on(spv_catch_up_hidden(None))
            .expect("the pass ends");
        assert_eq!(confirmed, 0);
        let steps = steps.0.lock().expect("steps lock").clone();
        assert_eq!(steps.len(), 100);
        let line = "reading 100 blocks for futures and assets";
        // The slot is process-wide: a test beside this one may write it too.
        assert!(
            steps.iter().any(|s| s.as_deref() == Some(line)),
            "{steps:?}"
        );
        assert_ne!(spv_sync_step().as_deref(), Some(line));
        drop(core);
    }

    /// P6-X123: an import into the running app scans in a round. Its end is
    /// the scan phase's: a find in the full blocks, made while the first-scan
    /// flag still stands for them, is checked from its own block, not from
    /// the wallet's start again.
    #[test]
    fn a_first_scan_that_ends_in_a_round_is_covered() {
        let fx = Fixture::new("x123-covered");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let wallet = X52aLateWallet::new(&fx);
        let (spv, _rx) = x52a_spv(&fx, side, None);
        let list = crate::hidden_heights::HiddenList::default();
        let mut spv = spv.with_hidden_list(Some(list));
        spv.startup(&wallet).expect("the startup completes");
        // As the attach of the imported wallet leaves it.
        spv.scan_covered = false;
        fx.db()
            .settings_set(crate::send::FIRST_SCAN_PENDING_KEY, "1")
            .expect("write");
        wallet.open.store(true, Ordering::SeqCst);
        spv.pump(&wallet).expect("the appear round completes");
        fx.db()
            .settings_set(crate::send::FIRST_SCAN_PENDING_KEY, "1")
            .expect("write");
        assert_eq!(spv.widened_floor(50).ok(), Some(50));
    }

    /// P6-X123: a closing app ends a fetch that would go on for minutes.
    #[test]
    fn a_closing_app_ends_the_fetch() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let asked = AtomicU32::new(0);
        let closing = || asked.fetch_add(1, Ordering::SeqCst) == 1;
        let cut = rt.block_on(or_stopped(std::future::pending::<u8>(), closing));
        assert_eq!((cut, asked.load(Ordering::SeqCst)), (None, 2));
        let whole = rt.block_on(or_stopped(async { 5u8 }, || true));
        assert_eq!(whole, Some(5));
    }

    /// Item 7b, the other side: an appear scan that reaches its end in the
    /// `Tip`'s own round has reported it itself, and owes no Sync (a later
    /// round would send a second `SteadyState`).
    #[test]
    fn x45b_appeared_wallet_whose_scan_ends_owes_no_sync() {
        let fx = Fixture::new("x45b-appear-done");
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        wallet.open.store(true, Ordering::SeqCst);
        side.tip.store(101, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(101));
        spv.pump(&wallet).expect("the appear round completes");
        assert_eq!(fx.scanned_height(), Some(101));
        assert!(!spv.scan_sync_owed, "the appear scan spoke for itself");

        side.tip.store(102, Ordering::SeqCst);
        side.head.lock().expect("head lock").push(x52a_tip(102));
        x52a_syncs(&mut rx);
        spv.pump(&wallet).expect("the next round completes");
        let syncs = x52a_syncs(&mut rx);
        assert_eq!(syncs.len(), 1, "the Tip's Sync only: {syncs:?}");
        assert_eq!(
            (syncs[0].phase, syncs[0].height, syncs[0].target_height),
            (SyncPhase::SteadyState, 102, 102)
        );
    }

    // ---- P6-X52b: X50 review notes; the header prune after a pump-path extension ----

    /// P6-X52b (X50 review C2): `watch_gained` answers on the first element
    /// `have` lacks, in either kind, with the membership rule it had: equal
    /// sets and lost-only sets are not growth, lost-and-gained is, also
    /// when the gain is an outpoint behind hash160s that all match and when
    /// the new set is the shorter one.
    #[test]
    fn x52b_watch_gained_is_membership_in_both_kinds() {
        let h = |n: u8| Hash160::of(&[n; 20]);
        let o = |n: u8| OutPoint {
            txid: Hash256::of(&[n; 32]),
            vout: u32::from(n),
        };
        let set = |hs: &[u8], os: &[u8]| WatchSet {
            hash160s: hs.iter().map(|n| h(*n)).collect(),
            outpoints: os.iter().map(|n| o(*n)).collect(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let have = set(&[1, 2, 3], &[10, 11, 12]);
        assert!(!watch_gained(&have, &have), "equal");
        assert!(
            !watch_gained(&have, &set(&[3, 2, 1], &[12, 11, 10])),
            "reordered"
        );
        assert!(!watch_gained(&have, &set(&[1, 2], &[10])), "lost only");
        assert!(
            !watch_gained(&have, &WatchSet::default()),
            "lost everything"
        );
        assert!(
            watch_gained(&have, &set(&[1, 2, 3, 4], &[10, 11, 12])),
            "a hash160"
        );
        assert!(
            watch_gained(&have, &set(&[1, 2, 3], &[10, 11, 12, 13])),
            "an outpoint"
        );
        assert!(
            watch_gained(&have, &set(&[4], &[])),
            "lost and gained a hash160: the shorter set is growth"
        );
        assert!(
            watch_gained(&have, &set(&[1, 2, 3], &[13])),
            "lost and gained an outpoint, every hash160 matching"
        );
        assert!(
            watch_gained(&WatchSet::default(), &set(&[1], &[])),
            "0 -> 1"
        );
        // The yes/no answer agrees with the list `diff_watch` builds.
        for now in [
            set(&[1, 2], &[10]),
            set(&[4], &[]),
            set(&[1, 2, 3], &[13]),
            set(&[3, 2, 1], &[12, 11, 10]),
        ] {
            assert_eq!(
                watch_gained(&have, &now),
                !diff_watch(&have, &now).is_empty(),
                "{now:?}"
            );
        }
    }

    /// The cut of `x50_failed_recheck_scan_still_runs_the_round` (marker
    /// 160, floor 100; the payments at 150 and 130 booked, the one at 105
    /// owed to the re-check), then the DEFERRED round with a fork in it:
    /// the re-check's first batch fails, the side's round still runs and
    /// reports a `Reorg` at `fork`, and the round returns the re-check's
    /// error at its end.
    fn x52b_deferred_recheck_round_with_a_fork(
        tag: &str,
        fork: u64,
    ) -> (Fixture, Arc<PumpSide>, RtWatch, SpvRuntime) {
        x52b_deferred_recheck_round_on(tag, fork, |side| side, false)
    }

    /// [`x52b_deferred_recheck_round_with_a_fork`] on a side wrapped by
    /// `wrap`; `prune_owed` marks a header prune as owed from the start
    /// (what a round held by the coverage gate leaves behind).
    fn x52b_deferred_recheck_round_on(
        tag: &str,
        fork: u64,
        wrap: impl FnOnce(Arc<PumpSide>) -> Arc<dyn SpvSide>,
        prune_owed: bool,
    ) -> (Fixture, Arc<PumpSide>, RtWatch, SpvRuntime) {
        let fx = Fixture::new(tag);
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let mid = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let far = tx(&[], &[(fx.hash_beyond(100), 400_000)], 3);
        let mut txs = BTreeMap::new();
        txs.insert(105, vec![far]);
        txs.insert(130, vec![mid]);
        txs.insert(150, vec![near]);
        let mut side = PumpSide::new(&fx.path, 100, txs);
        side.step = 20;
        let side = Arc::new(side);
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(wrap(side.clone()));
        spv.startup(&watch).expect("the startup completes");
        spv.prune_owed = prune_owed;
        side.tip.store(160, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(3, Ordering::SeqCst);
        assert!(spv.pump(&watch).is_err(), "the cut");
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), Some(100));
        assert_eq!(fx.count(UNSPENT_SUM), 300_000, "105 is still owed");

        side.tip.store(180, Ordering::SeqCst);
        side.batch_calls.store(0, Ordering::SeqCst);
        side.fail_on_batch.store(1, Ordering::SeqCst);
        *side.reorg.lock().expect("reorg lock") = Some(fork);
        let rounds = side.rounds.load(Ordering::SeqCst);
        let r = spv.pump(&watch);
        assert!(r.is_err(), "the re-check's error is still returned: {r:?}");
        assert_eq!(
            side.rounds.load(Ordering::SeqCst),
            rounds + 1,
            "the side's round ran all the same"
        );
        (fx, side, watch, spv)
    }

    /// P6-X52b (X50 review, missing test 1a): the deferred round (GPT F3)
    /// with a fork AT OR BELOW the floor (90, floor 100). The rewind takes
    /// the marker to the fork and drops the floor with it; the fork rescan
    /// from 91 runs with the stored window the re-check adopted before it
    /// failed, so the payment at 105 the re-check owed is booked in this
    /// very round. Nothing is skipped: the marker ends at the tip only
    /// after every block from 91 was scanned with the final window.
    #[test]
    fn x52b_deferred_recheck_round_with_a_fork_at_or_below_the_floor() {
        let (fx, side, watch, mut spv) = x52b_deferred_recheck_round_with_a_fork("x52b-f3-low", 90);
        // P6-X69: the rewind dropped the floor at 100. The fork rescan then
        // booked coins, and a booked coin owes its own check (its spend may
        // sit in a block the rescan had already passed): that is a new
        // floor, at the fork. This round's re-check had failed, so the next
        // round runs it (below).
        assert_eq!(
            growth_floor_key(&fx),
            Some(90),
            "the old floor went with the rewind; the rescan's coins left theirs"
        );
        assert_eq!(fx.scanned_height(), Some(180), "rescanned to the tip");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 3);
        assert_eq!(
            fx.count(UNSPENT_SUM),
            700_000,
            "the payment at 105 is booked by the fork rescan, each coin once"
        );
        assert!(
            spv.watch().hash160s.contains(&fx.hash_beyond(100)),
            "the rescan ran with the stored (grown) window"
        );

        side.fail_on_batch.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 3);
        assert_eq!(fx.count(UNSPENT_SUM), 700_000);
        assert_eq!(growth_floor_key(&fx), None);
        assert_eq!(fx.scanned_height(), Some(180));
    }

    /// P6-X52b (X50 review, missing test 1b): the deferred round with a
    /// fork BETWEEN the floor and the marker (120; floor 100, marker 160).
    /// The marker is rewound to the fork and the fork rescan covers 121 up
    /// to the tip, but the floor stays: the blocks 101..=120 still owe
    /// their re-check, and the payment at 105 is not booked yet. The next
    /// round's re-check books it and clears the floor.
    #[test]
    fn x52b_deferred_recheck_round_with_a_fork_between_floor_and_marker() {
        let (fx, side, watch, mut spv) =
            x52b_deferred_recheck_round_with_a_fork("x52b-f3-mid", 120);
        assert_eq!(
            growth_floor_key(&fx),
            Some(100),
            "a fork above the floor leaves it in place"
        );
        assert_eq!(fx.scanned_height(), Some(180), "the fork rescan went on");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 2);
        assert_eq!(
            fx.count(UNSPENT_SUM),
            300_000,
            "the payments at 130 and 150, once each; 105 is still owed"
        );

        side.fail_on_batch.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 3);
        assert_eq!(fx.count(UNSPENT_SUM), 700_000, "the re-check booked 105");
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
        assert_eq!(fx.scanned_height(), Some(180));
    }

    /// P6-X52b (X50 review, missing test 2): the hold in
    /// `lower_scanned_height`. A fresh runtime (it has not read the growth
    /// floor yet) gets a fork rewind while the settings cannot be read: the
    /// rewind is an error, nothing is written (the marker stays at 160),
    /// and the rewind is held. The next start retries it before anything
    /// scans: the scan then runs from the fork and books the new branch's
    /// payment at 155, which a marker left at 160 would never reach.
    #[test]
    fn x52b_fork_rewind_with_an_unreadable_floor_is_held_and_retried() {
        let fx = Fixture::new("x52b-hold");
        let side = Arc::new(PumpSide::new(&fx.path, 160, BTreeMap::new()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        {
            let mut first = fx.spv(side.clone());
            first.startup(&watch).expect("the startup completes");
        }
        assert_eq!(fx.scanned_height(), Some(160));
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        side.txs.lock().expect("txs lock").insert(155, vec![pay]);

        let mut spv = fx.spv(side.clone());
        fx.db()
            .conn()
            .execute_batch("ALTER TABLE settings RENAME TO settings_away;")
            .expect("the table goes away");
        let r = spv.rewind_scanned_height(150);
        fx.db()
            .conn()
            .execute_batch("ALTER TABLE settings_away RENAME TO settings;")
            .expect("the table comes back");
        assert!(
            matches!(r, Err(CoreError::Io(_))),
            "an unreadable floor fails the rewind: {r:?}"
        );
        assert_eq!(spv.pending_rewind, Some(150), "the rewind is held");
        assert_eq!(fx.scanned_height(), Some(160), "nothing was written");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);

        spv.startup(&watch).expect("the next start completes");
        assert_eq!(spv.pending_rewind, None, "the held rewind is on disk");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            1,
            "the scan ran from the fork: the payment at 155 is booked"
        );
        assert_eq!(fx.scanned_height(), Some(160));
    }

    /// A wallet like [`ShrinkWatch`] (its `extra` outpoints leave the set
    /// once `lost` is set) WITHOUT the one-transaction floored mark: its
    /// `mark_paid_floored` is the trait's default, which stores no floor.
    struct PlainMarkWatch {
        inner: RtWatch,
        extra: Vec<OutPoint>,
        lost: AtomicBool,
    }

    impl WalletWatch for PlainMarkWatch {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            let mut w = self.inner.watch()?;
            if !self.lost.load(Ordering::SeqCst) {
                w.outpoints.extend(self.extra.iter().copied());
            }
            Ok(w)
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            self.inner.mark_paid(hash)
        }
    }

    /// P6-X52b (X50 review, missing test 3): `mark_payees` with a MIXED
    /// set and a booking failure right after. The wallet's set lost 100
    /// outpoints (Final spends) and the mark of a payment to external 45
    /// gained addresses, so it is the shorter set; the wallet's mark stores
    /// no floor of its own. `mark_payees` must still see the growth (by
    /// membership) and put the floor on disk BEFORE the batch is booked:
    /// the booking fails, the round is cut, and the floor is what tells
    /// the next round to adopt the grown window. With a length test here
    /// the cut round left no floor, and the next round scanned on with the
    /// narrow window.
    #[test]
    fn x52b_mark_payees_stores_the_floor_for_a_mixed_set_before_a_failed_booking() {
        let fx = Fixture::new("x52b-mixed");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let extra: Vec<OutPoint> = (0..100u32)
            .map(|i| OutPoint {
                txid: tx(&[], &[(fx.hash(true, 0), 1)], 1_000 + i).txid(),
                vout: 0,
            })
            .collect();
        let watch = PlainMarkWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            extra: extra.clone(),
            lost: AtomicBool::new(false),
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(spv.watch().outpoints.len(), 100, "the runtime holds them");

        // A Tip turned the spends Final; a new block pays external 45 and
        // its booking fails.
        watch.lost.store(true, Ordering::SeqCst);
        side.tip.store(160, Ordering::SeqCst);
        side.txs
            .lock()
            .expect("txs lock")
            .insert(130, vec![near.clone()]);
        fx.db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions
                 WHEN NEW.txid = X'{}'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                txid_hex(&near)
            ))
            .expect("trigger installs");
        let r = spv.pump(&watch);
        fx.db()
            .conn()
            .execute_batch("DROP TRIGGER boom;")
            .expect("trigger drops");
        assert!(r.is_err(), "the booking fails the round: {r:?}");
        let stored = watch.watch().expect("the wallet's set");
        assert!(
            stored.len() < spv.watch().len(),
            "the wallet's set is the SHORTER one ({} < {})",
            stored.len(),
            spv.watch().len()
        );
        assert!(
            stored.hash160s.contains(&fx.hash_beyond(60)),
            "and it gained the addresses the mark opened"
        );
        assert!(
            !spv.watch().hash160s.contains(&fx.hash_beyond(60)),
            "the cut round left the runtime's window narrow"
        );
        assert_eq!(
            growth_floor_key(&fx),
            Some(100),
            "the floor is on disk although the wallet's set is the shorter one"
        );
        assert_eq!(fx.scanned_height(), Some(100), "the marker did not move");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 0);

        // The next round: the floor makes the re-check adopt the stored
        // window before the side scans on from the marker. A payment to a
        // newly covered address is found with it.
        side.txs.lock().expect("txs lock").insert(110, vec![far]);
        spv.pump(&watch).expect("the next round completes");
        let handed = side.extends.lock().expect("extends lock").clone();
        assert!(
            handed
                .iter()
                .any(|(_, w)| w.hash160s.contains(&fx.hash_beyond(60))
                    && !w.outpoints.iter().any(|o| extra.contains(o))),
            "the side got the grown set, without the spent coins"
        );
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 2);
        assert_eq!(fx.count(UNSPENT_SUM), 300_000);
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(growth_floor_key(&fx), None);
    }

    /// One `prune_after_scan` call as [`PruneSide`] saw it: the stored
    /// marker and the booked transactions at that moment, and the keep
    /// floor the runtime passed.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct PruneCall {
        marker: Option<u64>,
        booked: i64,
        min_wallet_tx: Option<u64>,
    }

    /// A [`PumpSide`] that records every `prune_after_scan`.
    struct PruneSide {
        inner: Arc<PumpSide>,
        prunes: Mutex<Vec<PruneCall>>,
    }

    impl PruneSide {
        fn new(inner: Arc<PumpSide>) -> Self {
            Self {
                inner,
                prunes: Mutex::new(Vec::new()),
            }
        }

        fn prunes(&self) -> Vec<PruneCall> {
            self.prunes.lock().expect("prunes lock").clone()
        }
    }

    impl SpvSide for PruneSide {
        fn headers(&self) -> Result<HeaderPhase, SpvError> {
            self.inner.headers()
        }

        fn sml(&self, tip: u64) -> Result<u64, SpvError> {
            self.inner.sml(tip)
        }

        fn sporks(&self) -> Result<(), SpvError> {
            self.inner.sporks()
        }

        fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
            self.inner.chainlock(tip)
        }

        fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
            self.inner.scan(watch, start)
        }

        fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
            self.inner.scan_batch(watch, start)
        }

        fn covers(&self, height: u64) -> bool {
            self.inner.covers(height)
        }

        fn mempool(&self) -> Result<MempoolPhase, SpvError> {
            self.inner.mempool()
        }

        fn pump(&self) -> Vec<SpvEvent> {
            self.inner.pump()
        }

        fn pump_round(&self) -> PumpRound {
            self.inner.pump_round()
        }

        fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
            self.inner.extend_watch(watch)
        }

        fn prune_after_scan(&self, min_wallet_tx: Option<u64>) {
            let db = WalletDb::open(&self.inner.db).expect("wallet db opens");
            let marker = db
                .settings_get("scanned_height")
                .expect("settings read")
                .and_then(|s| s.parse::<u64>().ok());
            let booked = db
                .conn()
                .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
                .expect("count");
            self.prunes.lock().expect("prunes lock").push(PruneCall {
                marker,
                booked,
                min_wallet_tx,
            });
        }
    }

    /// A wallet that is not there until `there` is set (created, restored
    /// or imported while the app runs), and that reports its lowest
    /// confirming block as the production wallet does.
    struct LateWatch {
        inner: RtWatch,
        db: PathBuf,
        there: AtomicBool,
    }

    impl WalletWatch for LateWatch {
        fn watch(&self) -> Result<WatchSet, SpvError> {
            if self.there.load(Ordering::SeqCst) {
                self.inner.watch()
            } else {
                Ok(WatchSet::default())
            }
        }

        fn mark_used(&self, internal: bool, index: u32) -> Result<(), SpvError> {
            self.inner.mark_used(internal, index)
        }

        fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
            self.inner.mark_paid(hash)
        }

        fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
            self.inner.mark_paid_floored(hash, floor)
        }

        fn min_tx_height(&self) -> Option<u64> {
            WalletDb::open(&self.db)
                .ok()?
                .conn()
                .query_row("SELECT MIN(height) FROM transactions", [], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .ok()
                .flatten()
                .and_then(|h| u64::try_from(h).ok())
        }
    }

    /// P6-X52b (X34 review C6): a wallet that appears while the app runs
    /// (a restore or an import) with a start below the stored headers.
    /// While the gate holds it the store is being extended down and
    /// nothing is pruned. In the round in which the appear scan reaches
    /// its fixed point (every block from the wallet's start to the tip
    /// scanned and booked) the side is told to prune, once, with the
    /// wallet's lowest confirming block as the keep floor. Before P6-X52b
    /// only the startup scan pruned: the store kept the headers down to
    /// the wallet's cover (to genesis: about 117 MB) until the next start.
    #[test]
    fn x52b_appear_scan_fixed_point_prunes_the_extended_headers_once() {
        let fx = Fixture::new("x52b-prune-appear");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let mut txs = BTreeMap::new();
        txs.insert(70, vec![pay]);
        let pump_side = Arc::new(PumpSide::new(&fx.path, 160, txs));
        // The side has no watch before the wallet is adopted: its own scan
        // step delivers nothing.
        pump_side.no_scan.store(true, Ordering::SeqCst);
        pump_side.store_base.store(121, Ordering::SeqCst);
        let side = Arc::new(PruneSide::new(pump_side.clone()));
        let watch = LateWatch {
            inner: RtWatch::new(fx.rt.clone(), false),
            db: fx.path.clone(),
            there: AtomicBool::new(false),
        };
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert!(spv.watch().is_empty(), "no wallet yet");
        let at_start = side.prunes().len();

        // The wallet appears; its own resume point (50) is below the
        // stored headers (base 121).
        fx.db()
            .settings_set("scanned_height", "50")
            .expect("the wallet's marker");
        watch.there.store(true, Ordering::SeqCst);
        for round in 0..2 {
            spv.pump(&watch).expect("a held round completes");
            assert!(spv.uncovered_below.is_some(), "round {round}: held");
            assert!(spv.watch().is_empty(), "round {round}: not adopted");
            assert_eq!(
                side.prunes().len(),
                at_start,
                "round {round}: no prune while the extension is awaited"
            );
        }
        assert_eq!(fx.scanned_height(), Some(50));

        // The side's header pass extended the store down.
        pump_side.store_base.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the appear scan completes");
        assert_eq!(spv.uncovered_below, None);
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(
            side.prunes()[at_start..],
            [PruneCall {
                marker: Some(160),
                booked: 1,
                min_wallet_tx: Some(70),
            }],
            "one prune, after the scan reached the tip and booked the payment, \
             keeping the headers from the wallet's lowest tx"
        );

        for _ in 0..2 {
            spv.pump(&watch).expect("a quiet round");
        }
        assert_eq!(
            side.prunes().len(),
            at_start + 1,
            "the prune is not repeated every round"
        );
    }

    /// P6-X52b (X34 review C6): the prune never runs while a scan still
    /// needs the older headers. The fork-gate case of P6-X34: a fork at 150
    /// while the marker lags at 100, the stored headers start at 110, so
    /// the fork rescan from 101 is held and the store is extended down.
    /// - Held round: no prune.
    /// - The store covers the start, but the round's scan delivers nothing
    ///   (scan peers away): the marker is still below the tip, no prune.
    /// - The scan reaches the tip: one prune, at marker = tip.
    #[test]
    fn x52b_no_prune_while_a_held_or_unfinished_scan_needs_the_headers() {
        let fx = Fixture::new("x52b-prune-wait");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let pump_side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let side = Arc::new(PruneSide::new(pump_side.clone()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        let at_start = side.prunes().len();

        pump_side
            .txs
            .lock()
            .expect("txs lock")
            .insert(120, vec![pay]);
        pump_side.tip.store(160, Ordering::SeqCst);
        pump_side.no_scan.store(true, Ordering::SeqCst);
        *pump_side.reorg.lock().expect("reorg lock") = Some(150);
        pump_side
            .tail
            .lock()
            .expect("tail lock")
            .push(SpvEvent::Tip {
                height: 160,
                hash: Hash256::of(&[0x52; 32]),
                pow_verified_through: 160,
                chainlocked_height: None,
                agreed: true,
            });
        pump_side.store_base.store(110, Ordering::SeqCst);
        spv.pump(&watch).expect("the held fork round completes");
        assert!(spv.uncovered_below.is_some(), "held");
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(side.prunes().len(), at_start, "held: no prune");

        // The extension landed; this round's scan step delivers nothing.
        pump_side.store_base.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(spv.uncovered_below, None, "the hold is over");
        assert_eq!(fx.scanned_height(), Some(100), "nothing scanned yet");
        assert_eq!(
            side.prunes().len(),
            at_start,
            "the marker is below the tip: the scan still needs the headers"
        );

        // The scan reaches the tip.
        pump_side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the scan round completes");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(
            side.prunes()[at_start..],
            [PruneCall {
                marker: Some(160),
                booked: 1,
                min_wallet_tx: None,
            }],
            "one prune, once the marker is at the tip"
        );
        spv.pump(&watch).expect("a quiet round");
        assert_eq!(side.prunes().len(), at_start + 1, "not repeated");
    }

    /// P6-X52b (X34 review C6): a steady state that never held a scan owes
    /// no prune: quiet rounds and plain new-block rounds do not call it
    /// (the startup scan's prune already ran).
    #[test]
    fn x52b_rounds_without_a_hold_do_not_prune() {
        let fx = Fixture::new("x52b-prune-none");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let pump_side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let side = Arc::new(PruneSide::new(pump_side.clone()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        let at_start = side.prunes().len();
        spv.pump(&watch).expect("a quiet round");
        pump_side
            .txs
            .lock()
            .expect("txs lock")
            .insert(103, vec![pay]);
        pump_side.tip.store(105, Ordering::SeqCst);
        spv.pump(&watch).expect("a new-block round");
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(side.prunes().len(), at_start);
    }

    /// P6-X52b (X34 review C6): a hold alone stops the prune, also when the
    /// stored marker is not below the tip. A fork at 90 with no new tip
    /// behind it (the pass failed after the truncation): the `Reorg` lowers
    /// the runtime's tip to 90 and the marker is rewound to 90, so "marker
    /// at the tip" holds, but the fork rescan from 91 is held below the
    /// stored headers (base 95) and still needs them. No prune until the
    /// store covers the start and the scan has run.
    #[test]
    fn x52b_no_prune_while_a_fork_rescan_is_held_at_a_lowered_tip() {
        let fx = Fixture::new("x52b-prune-fork");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let pump_side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let side = Arc::new(PruneSide::new(pump_side.clone()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        let at_start = side.prunes().len();

        pump_side
            .txs
            .lock()
            .expect("txs lock")
            .insert(93, vec![pay]);
        pump_side.no_scan.store(true, Ordering::SeqCst);
        *pump_side.reorg.lock().expect("reorg lock") = Some(90);
        pump_side.store_base.store(95, Ordering::SeqCst);
        spv.pump(&watch).expect("the held fork round completes");
        assert!(spv.uncovered_below.is_some(), "the fork rescan is held");
        assert_eq!(fx.scanned_height(), Some(90), "rewound to the fork");
        assert_eq!(spv.tip.height, 90, "the Reorg lowered the tip");
        assert_eq!(
            side.prunes().len(),
            at_start,
            "held: no prune, although the marker is at the (lowered) tip"
        );
        spv.pump(&watch).expect("a second held round");
        assert_eq!(side.prunes().len(), at_start, "still held: no prune");

        // The store covers the start; the scan runs from 91.
        pump_side.store_base.store(0, Ordering::SeqCst);
        pump_side.no_scan.store(false, Ordering::SeqCst);
        spv.pump(&watch).expect("the covered round completes");
        assert_eq!(spv.uncovered_below, None);
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(100));
        assert_eq!(
            side.prunes()[at_start..],
            [PruneCall {
                marker: Some(100),
                booked: 1,
                min_wallet_tx: None,
            }],
            "one prune, after the rescan from the fork"
        );
    }

    /// P6-X52b: an owed prune waits for a standing growth floor, also with
    /// the marker at the tip. The deferred round of
    /// `x52b_deferred_recheck_round_with_a_fork_between_floor_and_marker`
    /// leaves exactly that: marker 180 at the tip, floor 100, the re-check
    /// of 101..=120 still owed. Pruning there would drop the headers that
    /// re-check reads and send it through the coverage gate and a second
    /// extension. The prune runs in the round whose re-check clears the
    /// floor.
    #[test]
    fn x52b_no_prune_while_a_growth_floor_stands() {
        let prune_side: Arc<Mutex<Option<Arc<PruneSide>>>> = Arc::default();
        let slot = prune_side.clone();
        let (fx, side, watch, mut spv) = x52b_deferred_recheck_round_on(
            "x52b-prune-floor",
            120,
            move |inner| {
                let wrapped = Arc::new(PruneSide::new(inner));
                *slot.lock().expect("slot lock") = Some(wrapped.clone());
                wrapped
            },
            true,
        );
        let prune_side = prune_side
            .lock()
            .expect("slot lock")
            .clone()
            .expect("the side was wrapped");
        assert_eq!(growth_floor_key(&fx), Some(100));
        assert_eq!(fx.scanned_height(), Some(180), "the marker is at the tip");
        assert!(spv.prune_owed);
        let before = prune_side.prunes();
        assert!(
            before.iter().all(|p| p.marker == Some(100)),
            "only the startup's prune; the re-check still needs 101 up: {before:?}"
        );

        side.fail_on_batch.store(0, Ordering::SeqCst);
        spv.pump(&watch).expect("the next round completes");
        assert_eq!(growth_floor_key(&fx), None, "the re-check cleared it");
        let after = prune_side.prunes();
        assert_eq!(after.len(), before.len() + 1, "now the prune runs");
        assert_eq!(after.last().and_then(|p| p.marker), Some(180));
        assert!(!spv.prune_owed);
    }

    /// P6-X45b item 10 (X52b review C2). A resume point below the stored
    /// headers is held at the round's top, and the side's header pass
    /// extends the store INSIDE that same round, before its scan step: the
    /// hold is taken and released within one round, and the round's scan
    /// reaches the tip. That round prunes, once. Before, the prune was
    /// noted as owed only from a hold seen at a round's top or end, so
    /// this extension was never pruned in this run.
    #[test]
    fn x45b_hold_taken_and_released_in_one_round_prunes_once() {
        let fx = Fixture::new("x45b-prune-one-round");
        let pay = tx(&[], &[(fx.hash(false, 0), 100_000)], 1);
        let pump_side = Arc::new(PumpSide::new(&fx.path, 100, BTreeMap::new()));
        let side = Arc::new(PruneSide::new(pump_side.clone()));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let mut spv = fx.spv(side.clone());
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(fx.scanned_height(), Some(100));
        let at_start = side.prunes().len();

        // The chain grows to 160 in a round without a scan step (this
        // fake has no header store to ask, so a start past the known tip
        // is let through: the tip must be known first).
        pump_side
            .txs
            .lock()
            .expect("txs lock")
            .insert(120, vec![pay]);
        pump_side.tip.store(160, Ordering::SeqCst);
        pump_side
            .tail
            .lock()
            .expect("tail lock")
            .push(x52a_tip(160));
        pump_side.no_scan.store(true, Ordering::SeqCst);
        spv.pump(&watch).expect("the tip round completes");
        pump_side.no_scan.store(false, Ordering::SeqCst);
        assert_eq!(fx.scanned_height(), Some(100));
        assert!(!spv.pump_uncovered && !spv.prune_owed, "no hold so far");
        assert_eq!(side.prunes().len(), at_start);

        // The store's base sits above the resume point (101) when the
        // next round starts, and the side extends the store down in its
        // own round.
        pump_side.store_base.store(110, Ordering::SeqCst);
        pump_side.extend_in_round.store(true, Ordering::SeqCst);
        spv.pump(&watch).expect("the extension round completes");
        assert_eq!(
            spv.uncovered_below, None,
            "the hold did not outlive the round"
        );
        assert!(!spv.pump_uncovered);
        assert_eq!(fx.count("SELECT COUNT(*) FROM transactions"), 1);
        assert_eq!(fx.scanned_height(), Some(160));
        assert_eq!(
            side.prunes()[at_start..],
            [PruneCall {
                marker: Some(160),
                booked: 1,
                min_wallet_tx: None,
            }],
            "the round that extended the store and finished the scan prunes"
        );
        assert!(!spv.prune_owed);

        spv.pump(&watch).expect("a quiet round");
        assert_eq!(side.prunes().len(), at_start + 1, "not repeated");
    }

    // ---- P6-X60: no "scanned to the top" before the last growth pass ----

    /// The `Scanning` lines as `(height, target)`.
    fn x60_scan_lines(syncs: &[SyncProgress]) -> Vec<(u32, u32)> {
        syncs
            .iter()
            .filter(|p| p.phase == SyncPhase::Scanning)
            .map(|p| (p.height, p.target_height))
            .collect()
    }

    /// The scan lines at or past their target (what the import screen
    /// settles on and Home reads as synced) must be exactly one: the last.
    fn x60_assert_one_top_line_and_last(lines: &[(u32, u32)]) {
        let tops: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, (h, t))| *t > 0 && h >= t)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            tops,
            vec![lines.len() - 1],
            "one line at the top, the last one: {lines:?}"
        );
    }

    /// P6-X60 (the owner: "we don't want them to get messed up from a
    /// secondary scan they don't know is going on"). The startup scan's
    /// pass 1 books the payment to external 45, the window grows and the
    /// range is scanned again. Before, pass 1's last batch said "Scanning
    /// 100 of 100" ahead of the pass decision: the import screen settled
    /// on it and Home read synced while pass 2 ran unseen. Now the only
    /// line at the top is the last pass's, and the rescan is seen to start
    /// again from the range's floor.
    #[test]
    fn p6_x60_startup_growth_rescan_reports_the_top_only_after_the_last_pass() {
        let fx = Fixture::new("x60-start-grow");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![near]);
        txs.insert(60, vec![far]);
        let side = Arc::new(ScriptSide::new(100, 25, txs));
        let watch = RtWatch::new(fx.rt.clone(), false);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&watch).expect("the startup completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the rescan booked the payment to external 60"
        );
        let calls = side.calls.load(Ordering::SeqCst);
        assert!(
            calls > 4,
            "more than one pass of 4 batches ran ({calls} batches)"
        );
        let lines = x60_scan_lines(&x52a_syncs(&mut rx));
        x60_assert_one_top_line_and_last(&lines);
        assert!(
            lines.windows(2).any(|w| w[1].0 < w[0].0),
            "the rescan starts again from the floor: {lines:?}"
        );
    }

    /// P6-X60, the GUI's own order: a wallet imported while the app runs
    /// (the appear round) whose window grows in its scan. Before, every
    /// pass ended with "Scanning 100 of 100" ahead of the pass decision:
    /// the import screen settled on the first one and routed on while the
    /// rescans ran unseen. Now the only line at the top is the last
    /// pass's.
    #[test]
    fn p6_x60_appear_growth_rescan_reports_the_top_only_after_the_last_pass() {
        let fx = Fixture::new("x60-appear-grow");
        let near = tx(&[], &[(fx.hash(false, 45), 100_000)], 1);
        let far = tx(&[], &[(fx.hash_beyond(60), 200_000)], 2);
        let mut txs = BTreeMap::new();
        txs.insert(50, vec![near]);
        txs.insert(60, vec![far]);
        let side = Arc::new(PumpSide::new(&fx.path, 100, txs));
        let wallet = X52aLateWallet::new(&fx);
        let (mut spv, mut rx) = x52a_spv(&fx, side.clone(), None);
        spv.startup(&wallet)
            .expect("the wallet-less startup completes");
        wallet.open.store(true, Ordering::SeqCst);
        x52a_syncs(&mut rx);
        spv.pump(&wallet).expect("the appear round completes");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM transactions"),
            2,
            "the rescan booked the payment to external 60"
        );
        assert_eq!(fx.scanned_height(), Some(100));
        let lines = x60_scan_lines(&x52a_syncs(&mut rx));
        assert!(lines.len() > 1, "more than one pass reported: {lines:?}");
        x60_assert_one_top_line_and_last(&lines);
    }

    /// P7-S8-7 (item 2): a batch that books a payment but adds no coin,
    /// no address and no spender leaves the watch-set key alone — the
    /// cached set survives it (ONE build over the whole pass, where the
    /// general ledger counter would rebuild on the booking), and the
    /// cached set equals a fresh build at every boundary (the `check`
    /// watch proves it). The payment is OUR broadcast of the coin (the
    /// row and `spent_by` exist before the scan); the scan only mines
    /// it.
    #[test]
    fn p7_s8_7_payment_only_batch_keeps_the_cached_watch_set() {
        let _guard = crate::core::test_guard();

        fn run(tag: &str) -> (SyncCounters, Vec<String>) {
            let fx = Fixture::new(tag);
            // Book before the scan: the receive to external 0 (coin A),
            // then our own payment of it — the broadcast books the spend
            // (the tx row and `spent_by`). The payment goes to a hash
            // beyond the window — not a coin we watch, not a mark.
            let mut l = Ledger::open(&fx.path, Params::REGTEST).expect("the ledger opens");
            let fund = tx(&[], &[(fx.hash(false, 0), 10_000)], 1);
            l.apply(&LedgerEvent::Mined {
                tx: fund.clone(),
                height: 50,
                block_hash: Hash256::of(b"s8-7"),
            })
            .expect("the receive books");
            let stranger = fx.hash_beyond(55);
            let pay = tx(
                &[OutPoint {
                    txid: fund.txid(),
                    vout: 0,
                }],
                &[(stranger, 9_000)],
                2,
            );
            l.apply(&LedgerEvent::OwnBroadcast { tx: pay.clone() })
                .expect("the own payment books");
            drop(l);

            let mut txs = BTreeMap::new();
            txs.insert(150, vec![pay]);
            let side = Arc::new(ScriptSide::new(1_000, 100, txs));
            let watch = RtWatch::new(fx.rt.clone(), true);
            reset_sync_counters();
            let mut spv = fx.spv(side);
            spv.startup(&watch).expect("the startup completes");
            (
                sync_counters(),
                watch.mismatches.lock().expect("mismatch lock").clone(),
            )
        }

        let (c, mismatches) = run("s8-7-pay-only");
        assert!(mismatches.is_empty(), "{mismatches:?}");
        assert_eq!(
            c.watch_builds, 1,
            "one build over the pass — the mining batch's booking moves the \
             general ledger counter but not the utxo one: {c:?}"
        );
    }

    /// P7-S8-7 (item 4): a catching-up scan computes the balances at
    /// most once per 250 ms and always after its last batch — a skipped
    /// computation is owed, and every path that ends the scan (a clean
    /// pass, a stop mid-pass, an error) settles the owed one first. The
    /// injected clock advances 10 ms per call, so each 20-batch pass
    /// spans 200 ms — under the interval a pass may only compute once
    /// in-batch, so NO intermediate partial sums may appear in the
    /// `BalanceChanged` stream (one read per batch would), and the last
    /// event equals the ledger's.
    #[test]
    fn p7_s8_7_catchup_throttles_balance_reads_and_settles_the_owed_one() {
        let _guard = crate::core::test_guard();

        /// One catch-up scan: 2,000 blocks in 100-block batches, a
        /// payment (a coin to the derived address `i`) in each;
        /// `pause_at` sets the pause token when that batch starts (the
        /// stop surface this loop honours at batch boundaries),
        /// `fail_on_call` makes the side's Nth `scan_batch` fail.
        fn run(
            tag: &str,
            pause_at: Option<u64>,
            fail_on_call: u32,
        ) -> (
            Vec<crate::api::Balances>,
            Result<(), CoreError>,
            crate::api::Balances,
        ) {
            let fx = Fixture::new(tag);
            let mut txs = BTreeMap::new();
            for i in 0..20usize {
                txs.insert(
                    100 * i as u64 + 50,
                    vec![tx(&[], &[(fx.hash(false, i), 1_000_000)], i as u32)],
                );
            }
            let side = Arc::new(ScriptSide::new(2_000, 100, txs));
            if fail_on_call != 0 {
                side.fail_on_call.store(fail_on_call, Ordering::SeqCst);
            }
            // The stop surface: a token that starts FALSE — a concurrent
            // test reading it sees no pause until the hook sets it
            // (process-wide static; published and cleared around the
            // scan, so the true window is milliseconds).
            let pause = Arc::new(AtomicBool::new(false));
            if let Some(h) = pause_at {
                let p = pause.clone();
                side.hook
                    .lock()
                    .expect("hook lock")
                    .replace(Box::new(move |start| {
                        if start == h {
                            p.store(true, Ordering::SeqCst);
                        }
                    }));
            }
            rl_spv::scan::scanner::set_scan_pause(Some(pause.clone()));
            let (tx, mut rx) = broadcast::channel::<Event>(1024);
            let ledger = Ledger::open(&fx.path, Params::REGTEST).expect("the ledger opens");
            let tick = Arc::new(AtomicU64::new(0));
            let tc = tick.clone();
            let mut spv = SpvRuntime::new(
                Chain::Regtest,
                side.clone(),
                None,
                tx,
                Box::new(|| 1_000_000),
                Some(ledger),
            )
            .with_wallet_db(Some(fx.path.clone()))
            // The injected clock: +10 ms per call — a 20-batch scan
            // spans 200 ms, less than the 250 ms interval.
            .with_balance_clock(Box::new(move || {
                tc.fetch_add(10, Ordering::SeqCst) as i64 + 10
            }));
            let watch = RtWatch::new(fx.rt.clone(), false);
            let res = spv.startup(&watch);
            rl_spv::scan::scanner::set_scan_pause(None);

            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if let Event::BalanceChanged(b) = ev {
                    events.push(b);
                }
            }
            let want = map_balances(
                Ledger::open(&fx.path, Params::REGTEST)
                    .expect("the ledger reopens")
                    .balances()
                    .expect("balances"),
            );
            (events, res, want)
        }

        // Every balance a flush may emit is a whole number of booked
        // coins — a partial sum between the first and the last coin can
        // only come from an unthrottled per-batch read.
        fn no_partial_sums(events: &[crate::api::Balances], first: u64, last: u64) {
            for ev in events {
                assert!(
                    ev.confirmed_sats == 0
                        || ev.confirmed_sats == first
                        || ev.confirmed_sats == last,
                    "an intermediate batch sum leaked through the throttle: {ev:?}"
                );
            }
        }

        // Clean pass: the two startup reads carry 0, the first in-batch
        // read carries the first coin, each pass end (the main pass and
        // the spent-coin check pass) settles its owed read with the full
        // sum — never one read per batch (no partial sums).
        let (events, res, want) = run("s8-7-throttle-clean", None, 0);
        res.expect("the clean startup completes");
        no_partial_sums(&events, 1_000_000, 20_000_000);
        assert_eq!(
            events.last().copied(),
            Some(want),
            "the settled balance is the ledger's"
        );

        // Stop mid-pass (the token trips when batch 15 starts): the cut
        // pass settles its owed read at its end — the last `BalanceChanged`
        // is the 15-batch ledger's (15 coins; batch 15's own flush is
        // throttled, so that value can only come from the settle).
        let (events, res, want) = run("s8-7-throttle-stop", Some(1401), 0);
        res.expect("a paused scan ends the phase cleanly");
        no_partial_sums(&events, 1_000_000, 15_000_000);
        assert_eq!(
            events.last().copied(),
            Some(want),
            "the settled balance is the ledger's"
        );

        // Error mid-pass (the side's 12th `scan_batch` fails): the error
        // exit settles first — the last `BalanceChanged` is the
        // 11-batch ledger's.
        let (events, res, want) = run("s8-7-throttle-error", None, 12);
        assert!(
            res.is_err(),
            "the failing side ends the startup in error: {res:?}"
        );
        no_partial_sums(&events, 1_000_000, 11_000_000);
        assert_eq!(
            events.last().copied(),
            Some(want),
            "the settled balance is the ledger's"
        );
    }

    /// P6-X156-f1 (S8-7 review, finding M): a pump round that ends in an
    /// error sends the owed balance first, as every other way a scan ends
    /// does. Here the round cannot read its wallet settings (the file's
    /// folder is gone), so it fails at its head with a balance owed.
    #[test]
    fn an_errored_pump_round_settles_the_owed_balance() {
        let _guard = crate::core::test_guard();
        let fx = Fixture::new("x156-f1");
        let side = Arc::new(ScriptSide::new(200, 100, BTreeMap::new()));
        let (tx, mut rx) = broadcast::channel::<Event>(64);
        let ledger = Ledger::open(&fx.path, Params::REGTEST).expect("the ledger opens");
        let mut spv = SpvRuntime::new(
            Chain::Regtest,
            side,
            None,
            tx,
            Box::new(|| 1_000_000),
            Some(ledger),
        )
        .with_wallet_db(Some(fx.dir.join("gone").join("wallet.sqlite")));
        spv.balance_owed = true;
        let watch = RtWatch::new(fx.rt.clone(), false);
        let res = spv.pump(&watch);
        assert!(res.is_err(), "the round fails: {res:?}");
        let mut settled = false;
        while let Ok(ev) = rx.try_recv() {
            settled |= matches!(ev, Event::BalanceChanged(_));
        }
        assert!(settled, "the owed balance is sent before the error returns");
        assert!(!spv.balance_owed, "and is no longer owed");
    }
}

#[cfg(test)]
mod x80_tests {
    use super::{SendsHold, parse_sends_hold};

    /// P6-X80: the hold setting. No row or an empty value: no hold; `ask`
    /// and `keep` carry the time; anything else holds every send (a
    /// re-send could pay twice, so an unreadable hold fails closed).
    #[test]
    fn the_old_sends_hold_parses_and_fails_closed() {
        assert_eq!(parse_sends_hold(None), SendsHold::None);
        assert_eq!(parse_sends_hold(Some("")), SendsHold::None);
        assert_eq!(parse_sends_hold(Some("  ")), SendsHold::None);
        assert_eq!(
            parse_sends_hold(Some("ask 1781000000")),
            SendsHold::Before {
                at: 1_781_000_000,
                asking: true
            }
        );
        assert_eq!(
            parse_sends_hold(Some("keep 1781000000")),
            SendsHold::Before {
                at: 1_781_000_000,
                asking: false
            }
        );
        for bad in ["ask", "ask x", "keep -1", "later 5", "1781000000"] {
            assert_eq!(parse_sends_hold(Some(bad)), SendsHold::All, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod x113_tests {
    use super::*;

    fn slow(d: &str) -> FastRestoreError {
        FastRestoreError::TooSlow(d.into())
    }

    /// A read timeout anywhere in the exchange is "too slow"; a failure
    /// that is not about time, and a contradiction, keep their own words.
    #[test]
    fn a_timeout_is_too_slow_and_nothing_else_is() {
        use rl_electrum::ElectrumError as E;
        let text = |e: E| FastRestoreError::from_client("history burst", e).to_string();
        assert_eq!(
            text(E::Timeout),
            format!(
                "{ELECTRUM_TOO_SLOW}: history burst: electrum read timeout while waiting for a reply"
            )
        );
        for e in [E::Disconnected, E::Stopped, E::Malformed("x".into())] {
            let t = text(e);
            assert!(
                t.starts_with("electrum exchange failed: history burst: "),
                "{t}"
            );
        }
        assert_eq!(
            FastRestoreError::Disagreed("status differs".into()).to_string(),
            "electrum exchange failed: electrum completeness cross-check disagreed: status differs"
        );
    }

    /// The last error is the one told, but a slow server does not hide an
    /// earlier contradiction.
    #[test]
    fn a_slow_server_does_not_hide_a_contradiction() {
        let tip = || FastRestoreError::TipMismatch("t".into());
        let gone = || FastRestoreError::Exchange("g".into());
        let is = |e: FastRestoreError, want: &FastRestoreError| {
            assert_eq!(e.to_string(), want.to_string());
        };
        is(FastRestoreError::after(None, slow("a")), &slow("a"));
        is(FastRestoreError::after(Some(gone()), slow("a")), &slow("a"));
        is(FastRestoreError::after(Some(tip()), slow("a")), &tip());
        is(
            FastRestoreError::after(Some(FastRestoreError::Disagreed("d".into())), slow("a")),
            &FastRestoreError::Disagreed("d".into()),
        );
        is(FastRestoreError::after(Some(slow("a")), tip()), &tip());
        // P6-X121: nor does a broken exchange (a passing toast since then).
        is(FastRestoreError::after(Some(tip()), gone()), &tip());
    }

    /// The log's line says the reason without naming a tx, a scripthash or
    /// an address, whatever text the server sent.
    #[test]
    fn the_log_line_names_no_hash_and_no_address() {
        let sh = "8b01df4e368ea28f8dc0423bcf7a4923e3a12d307c875e47a0cfbf90b5c39161";
        let addr = "RMrpKvgkVFcuJXFTdKnGiLKNvGEPTZWmvg";
        let line = FastRestoreError::Disagreed(format!(
            "scripthash {sh} status differs: primary reports Hash(\"{sh}\"),\n{addr} 1459940 {}",
            &sh[..10]
        ))
        .log_line("x1.example.org:50002");
        for secret in [sh, addr, &sh[..10]] {
            assert!(!line.contains(secret), "{line}");
        }
        assert!(
            line.starts_with("spv: electrum fast restore from x1.example.org:50002 failed: "),
            "{line}"
        );
        assert!(line.contains("cross-check disagreed: scripthash <...> status differs"));
        assert!(line.contains("1459940"), "a height is said: {line}");
        assert!(!line.contains('\n'), "{line}");
        let long = FastRestoreError::Exchange("word ".repeat(500)).log_line("s:1");
        assert!(long.len() < 400, "{}", long.len());
    }

    /// The counter's slot: nothing listed is `None`, and a count above the
    /// total is never handed out.
    #[test]
    fn the_counter_slot_never_passes_its_total() {
        let slot = |done, total| unpack_progress(pack_progress(done, total));
        assert_eq!(slot(0, 0), None);
        assert_eq!(slot(0, 3_815), Some((0, 3_815)));
        assert_eq!(slot(1_200, 3_815), Some((1_200, 3_815)));
        assert_eq!(slot(4_000, 3_815), Some((3_815, 3_815)));
        let top = usize::try_from(u32::MAX).unwrap();
        assert_eq!(
            slot(top, top),
            Some((u64::from(u32::MAX), u64::from(u32::MAX)))
        );
    }

    /// The counter is shown at once, then at most every 250 ms.
    #[test]
    fn the_counter_is_shown_at_most_every_quarter_second() {
        let t0 = Instant::now();
        let mut last = None;
        let shown: Vec<u64> = (0..1_000u64)
            .step_by(10)
            .filter(|ms| progress_nudge_due(&mut last, t0 + Duration::from_millis(*ms)))
            .collect();
        assert_eq!(shown, vec![0, 250, 500, 750]);
    }
}

// P6-X121: the history a server refuses as too long.
#[cfg(test)]
mod x121_tests {
    use super::*;

    /// Both forms of the refusal — our per-address cap and the server's
    /// own JSON-RPC reply — are the class's own; neither is "too slow"
    /// and a JSON-RPC error that does not say it stays an exchange
    /// failure.
    #[test]
    fn both_forms_of_a_too_long_history_are_their_own_class() {
        use rl_electrum::ElectrumError as E;
        let cap = FastRestoreError::from_client(
            "history burst",
            E::HistoryTooLarge {
                cap: 10_000,
                detail: "one address over the cap".into(),
            },
        );
        let cap_text = cap.to_string();
        assert!(cap_text.starts_with(HISTORY_TOO_LARGE), "{cap_text}");
        assert!(cap_text.contains("10000"), "{cap_text}");

        let rpc = FastRestoreError::from_client(
            "history.burst",
            E::Rpc {
                code: -8,
                message: "History too large".into(),
            },
        );
        let rpc_text = rpc.to_string();
        assert!(rpc_text.starts_with(HISTORY_TOO_LARGE), "{rpc_text}");

        let other = FastRestoreError::from_client(
            "block.headers",
            E::Rpc {
                code: -32600,
                message: "Invalid Request".into(),
            },
        );
        let other_text = other.to_string();
        assert!(
            other_text.starts_with("electrum exchange failed: "),
            "{other_text}"
        );
    }

    /// The refusal is about our data: a later slow server never hides it, and it
    /// hides no contradiction.
    #[test]
    fn a_slow_server_does_not_hide_a_too_long_history() {
        let big = || FastRestoreError::HistoryTooLarge("one address over the cap".into());
        let slow = || FastRestoreError::TooSlow("a".into());
        let tip = || FastRestoreError::TipMismatch("t".into());
        let is = |e: FastRestoreError, want: &FastRestoreError| {
            assert_eq!(e.to_string(), want.to_string());
        };
        is(FastRestoreError::after(None, big()), &big());
        is(FastRestoreError::after(Some(big()), slow()), &big());
        is(FastRestoreError::after(Some(slow()), big()), &big());
        is(FastRestoreError::after(Some(big()), tip()), &tip());
        is(FastRestoreError::after(Some(tip()), big()), &tip());
    }

    /// The log's line for the class never names an address, whatever the
    /// server's reply said.
    #[test]
    fn the_log_line_masks_a_too_long_history() {
        let addr = "RMrpKvgkVFcuJXFTdKnGiLKNvGEPTZWmvg";
        let e = FastRestoreError::from_client(
            "history burst",
            rl_electrum::ElectrumError::Rpc {
                code: -8,
                message: format!("history too large for {addr}"),
            },
        );
        let line = e.log_line("x1.example.org:50002");
        assert!(!line.contains(addr), "{line}");
        assert!(
            line.starts_with("spv: electrum fast restore from x1.example.org:50002 failed: "),
            "{line}"
        );
        assert!(line.contains(HISTORY_TOO_LARGE), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }
}
