//! The Home screen view model (P5-B1-1, PLAN §7.2): the balances card
//! (Available large, Pending / Locked small), the fiat line, the sync pill and
//! the five newest activity rows.
//!
//! Pure state — no Slint platform: the screen binds the `Home` global
//! (`ui/screens/home.slint`) and [`sync_to_global`] writes it (the app VM's
//! sync path calls that). Formatting lives in [`super::format`] (decision 4's
//! unit tests) so every string is testable without the test backend.
//!
//! Data flow (PLAN §4.5): the pump's flushes carry the coalesced latest
//! values — `apply_flush` takes the latest `Balances`/`SyncProgress` and
//! applies EVERY `TxChanged` in order (decision 3: recent activity refreshes
//! on `TxChanged`, never collapsed). A price lookup lands through
//! [`HomeVm::set_fiat_reply`] (P6-X39: a price shows the figure, a failed
//! lookup the `≈ —` placeholder with its tip, lookups off hide the line).

use std::cell::Cell;
use std::collections::HashMap;

use rl_core::Txid;
use rl_core::api::{
    Balances, FiatPrice, FutureLock, HeldSends, PeerSummary, SyncPhase, SyncProgress, TxSummary,
};
use rl_core::spv::{FastRestoreStatus, ScanState};

use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{ActivityRow, App, BadgeStatus, Home as HomeGlobal};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::format;
use super::onboarding_restore::ScanContext;
use super::sync_bar::{SyncBar, bar_synced, scan_owed};

/// How many recent-activity rows the home shows (decision 3).
pub const RECENT_LIMIT: usize = 5;

/// One activity row, pre-formatted (the VM formats; the `.slint` binds).
/// Shared by Home's recent rows and the Futures page's history (P6-X130) —
/// both bind the same `ActivityRow` in their Slint screens.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The badge colour variant ([`format::status_badge`]).
    pub badge: BadgeStatus,
    /// The full badge text ("Unconfirmed 0/6", "Unconfirmed 3/6", "Confirmed");
    /// empty = the status word.
    pub badge_label: String,
    /// A verified InstantSend lock: show the lock icon beside the badge.
    pub instant_locked: bool,
    /// The counterparty title (the user label, or the network name).
    pub title: String,
    /// The row's day and clock ("Today - 3:42 PM"; P6-X37,
    /// [`format::TimeSettings::row_time`]).
    pub subtitle: String,
    /// P6-X111: the row badge's kind in the countdown slot — "" = a normal
    /// payment: "future" (the lock), "mined" (the pickaxe), "node" (the
    /// server). A future wins over a reward tag: the unlock state is what
    /// the row needs first.
    pub badge_kind: String,
    /// P6-X111: the badge's words ("Locked: 10 blocks", "Unlocked", "Mined",
    /// "Node reward"); "" with an empty kind.
    pub badge_word: String,
    /// P6-X111: "future" only — the coin is matured (the open lock, success
    /// colour).
    pub badge_unlocked: bool,
    /// P6-X111-f1: the badge's long sentence ("" without a badge).
    pub badge_tip: String,
    /// The signed net amount at the decimals in force (P6-X37,
    /// [`format::browse_net`]).
    pub trailing: String,
    /// P6-V28: the txid (display hex) the row opens.
    pub txid: String,
}

/// P6-X130: the ONE row formatting Home's recent rows and the Futures
/// page's history share — badges through [`format::status_badge`] (the
/// same mapping as Activity — P5-B1-R finding 3: the tip is the reference),
/// one badge per row (a row that is a future carries its lock badge, the
/// same [`super::futures::badge`] as Activity and the detail — joined by
/// txid against the futures locks), and title/time/amount at the settings
/// in force (decimals, time zone, 24 h — [`format::time_settings`]).
#[must_use]
pub fn format_rows(
    txs: &[TxSummary],
    futures_locks: &[FutureLock],
    tip: Option<u32>,
    now: i64,
) -> Vec<Row> {
    // P6-V30d: the zone once per refresh, not per row — the effective
    // display zone and hour format (P6-V44).
    let times = format::time_settings();
    let futures_by_txid: HashMap<&Txid, &FutureLock> =
        futures_locks.iter().map(|l| (&l.txid, l)).collect();
    txs.iter()
        .map(|t| {
            let sb = format::status_badge(
                t.status,
                t.height,
                tip,
                t.instant_locked,
                t.reward.is_some(),
            );
            // P6-X111: the ONE badge per row.
            let rb = super::futures::row_badge(
                futures_by_txid.get(&t.txid).copied(),
                t.reward,
                tip,
                now,
            );
            Row {
                badge: sb.badge,
                badge_label: sb.label,
                instant_locked: sb.instant_locked,
                title: format::row_title(t, None, None),
                // P6-X37 item 7: "Today - 3:42 PM".
                subtitle: times.row_time(t.timestamp, now),
                badge_kind: rb.kind.to_owned(),
                badge_word: rb.word,
                badge_unlocked: rb.unlocked,
                badge_tip: rb.tip,
                // P6-X37: the browsed amount, at the decimals in force.
                trailing: format::browse_net(t.net_sats),
                txid: t.txid.to_display_hex(),
            }
        })
        .collect()
}

/// P6-X130: a [`Row`] into the Slint-side [`ActivityRow`] — the one
/// mapping Home's recent rows and the Futures page's history write.
#[must_use]
pub fn row_to_activity(r: Row) -> ActivityRow {
    ActivityRow {
        badge_status: r.badge,
        badge_label: SharedString::from(r.badge_label),
        instant_locked: r.instant_locked,
        title: SharedString::from(r.title),
        subtitle: SharedString::from(r.subtitle),
        badge_kind: SharedString::from(r.badge_kind),
        badge_word: SharedString::from(r.badge_word),
        badge_unlocked: r.badge_unlocked,
        badge_tip: SharedString::from(r.badge_tip),
        trailing: SharedString::from(r.trailing),
        txid: SharedString::from(r.txid),
    }
}

/// What Home's fiat line under Available shows (P6-X39).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum FiatLine {
    /// No line: no answer yet (the first lookup is on its way, or a node-less
    /// app never sends one). Lookups may be off, so no placeholder either.
    #[default]
    Unknown,
    /// No line: price lookups are off (Settings → Services).
    Off,
    /// `≈ —` with the tip: the last lookup found no price, or a currency
    /// change's lookup is on its way. The line keeps its place, so the card
    /// does not jump.
    Unavailable,
    /// The figure ("≈ $12.00").
    Price(FiatPrice),
}

/// P6-X80: the toast when Core refused the answer to the old-backup
/// question (the card stays, so the user can answer again).
pub const HELD_SENDS_NOT_SAVED: &str = "Your answer was not saved. Try again.";

/// P6-X69c: the plain note Home shows under the balance while X69's
/// settled-state slot (`rl_core::spv::spv_scan_state`) is unsettled — the
/// balance is what the scan has found SO FAR, not final (design §2: "Home
/// shows what is found so far under a plain note"; §8 item 4, the owner's
/// words), and that nothing can be sent meanwhile (P6-X118).
pub const UNSETTLED_NOTE: &str =
    "Still scanning. This balance is not final yet. Sending is off until the scan is done.";

/// P6-X118: more blocks than this left to scan when a restore or an import
/// comes to Home, and a notice says what goes on.
pub const SCAN_NOTICE_BLOCKS: u32 = 20_000;

/// P6-X69c: Home's two status lines under the balance, from X69's
/// settled-state slot — NEVER inferred from a timer or the balance (design
/// §3.3):
///
/// - `Initial`: the first scan is running → [`UNSETTLED_NOTE`] only (its
///   progress is the sync bar's, P6-X110).
/// - `Recheck`: the balance is not final → [`UNSETTLED_NOTE`], plus the
///   re-check's words and its real numbers on a second line ([`recheck_lines`]:
///   "Checking for spent coins" / "Block X of Y", X = the cursor, Y = the
///   marker — the sync progress the re-check emits per batch); without a
///   `Scanning` progress yet, the bare words (never a lie about numbers
///   that are not there).
/// - `CatchUp`: everything stored is final → no note; while new blocks are
///   being added (a `Scanning` progress below its target) the transient
///   "Catching up N new blocks" (N = the gap; "Catching up 1 new block" for
///   one); once caught up, nothing.
/// - `Settled` / `None` (no scan phase in this process yet): nothing.
///
/// Returns `(note, words)`; an empty string = the line is removed from the
/// screen.
#[must_use]
pub fn scan_note_lines(state: Option<ScanState>, sync: Option<&SyncProgress>) -> (String, String) {
    match state {
        Some(ScanState::Initial) => (crate::i18n::tr(UNSETTLED_NOTE).into_owned(), String::new()),
        Some(ScanState::Recheck) => {
            let (title, count) = recheck_lines(state, sync).unwrap_or_default();
            let words = if count.is_empty() {
                title
            } else {
                format!("{title}\n{count}")
            };
            (crate::i18n::tr(UNSETTLED_NOTE).into_owned(), words)
        }
        Some(ScanState::CatchUp) => match sync {
            Some(s) if s.phase == SyncPhase::Scanning && s.target_height > s.height => {
                let n = s.target_height - s.height;
                let words = if n == 1 {
                    crate::i18n::tr("Catching up 1 new block").into_owned()
                } else {
                    crate::i18n::tr_args(
                        "Catching up {} new blocks",
                        &[&format::group_digits(n.into())],
                    )
                };
                (String::new(), words)
            }
            _ => (String::new(), String::new()),
        },
        Some(ScanState::Settled) | None => (String::new(), String::new()),
    }
}

/// The home view model: the latest balances + sync progress, the fiat line
/// and the recent rows (upserted per `TxChanged`, sorted
/// (timestamp desc, txid), capped at [`RECENT_LIMIT`] — decision 3).
pub struct HomeVm {
    /// The latest `Balances` (zero until the first event / snapshot).
    balances: Balances,
    /// The latest `SyncProgress` (none until the first sync / snapshot).
    sync: Option<SyncProgress>,
    /// The fiat line's state (P6-X39).
    fiat: FiatLine,
    /// The last seen tip height (the "Confirmed n" badge reference — P5-B1-R
    /// finding 3: the Home rows match Activity's badges).
    tip: Option<u32>,
    /// P6-X76b: the ledger's future locks (`Core::futures`) — a recent row
    /// that is a future carries the lock badge (joined by txid).
    futures: Vec<FutureLock>,
    /// The recent rows' raw data, sorted (timestamp desc, txid), capped.
    txs: Vec<TxSummary>,
    /// The minute bucket of the last relative-time re-format (P5-FX-012
    /// item 4): the 200 ms tick re-formats the rows' subtitles only when
    /// the minute changes — five rewrites a second would be pure churn.
    time_minute: i64,
    /// The ONE scan-paused flag (P5-FX-020d: 004b's `paused_scan` absorbs
    /// 020b's separate `scan_paused` — the banner and the pill must agree).
    /// Raised when a restore/import cancel keeps the wallet (the scan
    /// PAUSED, never stopped — P5-FX-004b, the owner D5) and the app converges
    /// on Home; cleared by the banner's Resume or when the resumed scan
    /// settles (`AppVm::handle_flush`). It also feeds the sync pill: a
    /// paused scan exits to `SteadyState`, so without the flag the pill
    /// would read "Synced" for a paused wallet (Fable 020 item 4).
    paused_scan: bool,
    /// P6-X118: a restore or import came to its end: the scan notice is
    /// decided once, on Home, from the first line with a scan height.
    scan_notice_due: bool,
    /// P6-X118: the scan notice is up (until OK, Escape, or the scan's end).
    scan_notice: bool,
    /// P6-X151: why a Fast restore or import scans blocks after all ("" = none).
    scan_notice_lead: &'static str,
    /// P6-M15 (the owner, 11-21): the wallet has reached a settled steady
    /// state this session — `SteadyState` at the target with nothing
    /// running (no step, pause, retry, error or uncovered range). From then
    /// on the per-block round at the tip keeps the pill on "Synced"
    /// ([`format::sync_pill`]'s `steady_seen`). A `Cell` because the pill is
    /// formatted from `&self` ([`sync_to_global`]), where the runtime's step
    /// is read; it never clears (a wallet that falls behind shows "Syncing"
    /// through the block gap, not through this flag).
    steady_seen: Cell<bool>,
    /// P6-V15 (finding 024): the latest `PeerSummary` (`None` until the
    /// first report — the pill reads "Connecting…").
    peers: Option<PeerSummary>,
    /// P6-V15: Network's "Show peers on Home" (gui.toml
    /// `show_peers_on_home`, default on since P6-W27) — the pill exists only
    /// while on.
    show_peers: bool,
    /// P6-X80: the question about an OLD backup's unconfirmed sends
    /// (`Core::held_sends`, read on Home entry); `None` when nothing is
    /// asked.
    held_sends: Option<HeldSends>,
    /// P6-X80: the answer that is out ("Send again" = `true`); its buttons
    /// wait until it lands.
    held_answer: Option<bool>,
    /// P6-X69c: X69's settled-state slot (`rl_core::spv::spv_scan_state`) —
    /// the ONLY source of [`scan_note_lines`] (never inferred from a timer
    /// or the balance). The app polls the slot into it on every home write
    /// (`AppVm::write_home`); the slot is sticky — `None` means no scan
    /// phase has run in the process yet (a node-less app / test), so the
    /// poll never overrides a value a test seam set.
    scan_state: Option<ScanState>,
    /// P6-X110: the sync progress bar (and the pill's percent).
    bar: SyncBar,
}

impl Default for HomeVm {
    /// [`HomeVm::new`]: the peers pill on (P6-X24).
    fn default() -> Self {
        Self::new()
    }
}

impl HomeVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Home;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (zero balances, no sync, no fiat, no rows). The peers
    /// pill starts on, like gui.toml's `show_peers_on_home` default (P6-W27).
    /// The same as [`Default`] (P6-X24: the derived `Default` had the pill
    /// off).
    #[must_use]
    pub fn new() -> Self {
        Self {
            balances: Balances::default(),
            sync: None,
            fiat: FiatLine::Unknown,
            tip: None,
            futures: Vec::new(),
            txs: Vec::new(),
            time_minute: 0,
            paused_scan: false,
            scan_notice_due: false,
            scan_notice: false,
            scan_notice_lead: "",
            steady_seen: Cell::new(false),
            peers: None,
            show_peers: true,
            held_sends: None,
            held_answer: None,
            scan_state: None,
            bar: SyncBar::default(),
        }
    }

    /// The latest balances (zero until the first update).
    #[must_use]
    pub fn balances(&self) -> &Balances {
        &self.balances
    }

    /// The latest sync progress (none until the first update).
    #[must_use]
    pub fn sync(&self) -> Option<SyncProgress> {
        self.sync.clone()
    }

    /// The shown fiat price (`None`: no figure — the line is hidden or shows
    /// the placeholder, see [`Self::fiat_line`]).
    #[must_use]
    pub fn fiat(&self) -> Option<&FiatPrice> {
        match &self.fiat {
            FiatLine::Price(p) => Some(p),
            _ => None,
        }
    }

    /// The fiat line's state (P6-X39).
    #[must_use]
    pub fn fiat_line(&self) -> &FiatLine {
        &self.fiat
    }

    /// Apply one pump flush: the latest balances + sync, then EVERY `TxChanged`
    /// in arrival order (decision 3).
    pub fn apply_flush(&mut self, flush: &UiFlush) {
        self.bar
            .note(flush.sync.as_ref(), flush.peers.map(|p| p.connected));
        if let Some(b) = flush.balances {
            self.balances = b;
        }
        if let Some(ref s) = flush.sync {
            // P6-X59 (rc.1 polish item 1): the pill shows a retry error in
            // user words (format::sync_error_detail); Core's raw text goes
            // to the log only (stderr, which a release build writes to
            // rl-gui.log), once per new error — not on every countdown.
            if let Some(raw) = s.last_error.as_deref()
                && self.sync.as_ref().and_then(|p| p.last_error.as_deref()) != Some(raw)
            {
                eprintln!("sync: retrying after: {raw}");
            }
            self.sync = Some(s.clone());
        }
        if let Some(t) = flush.tip {
            self.tip = Some(t.height);
        }
        if let Some(p) = flush.peers {
            self.peers = Some(p);
        }
        for tx in &flush.txs {
            self.apply_tx(tx);
        }
    }

    /// Upsert one history row: replace by txid, re-sort (timestamp desc,
    /// txid), cap at [`RECENT_LIMIT`] (decision 3).
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        if let Some(slot) = self.txs.iter_mut().find(|t| t.txid == tx.txid) {
            *slot = tx.clone();
        } else {
            self.txs.push(tx.clone());
        }
        self.txs.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| a.txid.cmp(&b.txid))
        });
        self.txs.truncate(RECENT_LIMIT);
    }

    /// Show or hide the peers pill (P6-V15: Network's switch pushes it here
    /// at once, and the loaded gui.toml seeds it at start).
    pub fn set_show_peers(&mut self, on: bool) {
        self.show_peers = on;
    }

    /// Whether the peers pill shows (Network's "Show peers on Home").
    #[must_use]
    pub const fn show_peers(&self) -> bool {
        self.show_peers
    }

    /// The latest peer summary (`None` = no report yet).
    #[must_use]
    pub fn peers(&self) -> Option<PeerSummary> {
        self.peers
    }

    /// Store a price lookup's answer (P6-X39): lookups off hide the line; on,
    /// a price shows the figure and no price the `≈ —` placeholder (before,
    /// a failed lookup hid the line, so the card jumped and nothing said why).
    pub fn set_fiat_reply(&mut self, lookups_on: bool, price: Option<FiatPrice>) {
        self.fiat = match (lookups_on, price) {
            (false, _) => FiatLine::Off,
            (true, Some(p)) => FiatLine::Price(p),
            (true, None) => FiatLine::Unavailable,
        };
    }

    /// The wallet's currency changed (P6-X39): the shown figure is in the old
    /// currency, so the placeholder holds the line until the new lookup lands.
    /// A hidden line stays hidden (lookups off, or no answer yet).
    pub fn set_fiat_pending(&mut self) {
        if matches!(self.fiat, FiatLine::Price(_)) {
            self.fiat = FiatLine::Unavailable;
        }
    }

    /// The price setting could not be read (P6-X39 review C4): no line, as
    /// before the first answer — it is not known that lookups are on.
    pub fn set_fiat_unknown(&mut self) {
        self.fiat = FiatLine::Unknown;
    }

    /// Pin the last seen tip height (the confirmation-count reference for
    /// the badges). Production code receives it from the sync flush; a UI
    /// test that never flushes a sync sets it directly.
    pub fn set_tip(&mut self, height: u32) {
        self.tip = Some(height);
    }

    /// P6-X76b: the ledger's future locks (`Core::futures`) — the recent
    /// rows' lock badges (a row that is a future joins by txid).
    pub fn set_futures(&mut self, locks: Vec<FutureLock>) {
        self.futures = locks;
    }

    /// Whether the wallet's scan is paused — the ONE flag behind BOTH the
    /// "Scan paused — Resume" banner (P5-FX-004b, the owner D5) and the pill's
    /// `"Scan paused"` state (Fable 020 item 4; P5-FX-020d merged the two).
    /// Set by `AppVm::converge_on_paused_wallet` (a cancel that kept the
    /// wallet); cleared by the banner's Resume or when the resumed scan
    /// settles.
    #[must_use]
    pub const fn paused_scan(&self) -> bool {
        self.paused_scan
    }

    /// Raise or clear the paused-scan flag (the banner and the pill follow
    /// it together).
    pub fn set_paused_scan(&mut self, paused: bool) {
        self.paused_scan = paused;
    }

    /// P6-X80: the old-backup question Home shows (`None`: no card).
    #[must_use]
    pub const fn held_sends(&self) -> Option<HeldSends> {
        self.held_sends
    }

    /// P6-X80: a `Core::held_sends` read landed, or an answer was taken
    /// (`None`).
    pub fn set_held_sends(&mut self, held: Option<HeldSends>) {
        self.held_sends = held;
    }

    /// P6-X80: the answer that is out, if any ("Send again" = `true`; the
    /// card's buttons are disabled meanwhile).
    #[must_use]
    pub const fn held_answer(&self) -> Option<bool> {
        self.held_answer
    }

    /// P6-X80: an answer went out (`Some`), or a refused one landed
    /// (`None`: the card stays and its buttons work again).
    pub fn set_held_answer(&mut self, answer: Option<bool>) {
        self.held_answer = answer;
    }

    /// P6-X69c: X69's settled-state slot value, or `None` before any scan
    /// phase has run in the process (no note then — a node-less app never
    /// claims a balance is not final).
    #[must_use]
    pub const fn scan_state(&self) -> Option<ScanState> {
        self.scan_state
    }

    /// P6-X69c: the app polls `rl_core::spv::spv_scan_state()` into this on
    /// every home write. The slot is sticky — the poll keeps a `None`
    /// reading (it only overrides on `Some`), so the tests' seam survives.
    pub fn set_scan_state(&mut self, state: Option<ScanState>) {
        if state.is_some() {
            self.scan_state = state;
        }
    }

    /// The sync pill's `(text, syncing, detail)` for the latest progress and
    /// the runtime's current step (`rl_core::spv::spv_sync_step` in the app;
    /// tests pass their own) — "Syncing 0 %" before any progress. Latches
    /// the session's first settled steady state first (P6-M15), so the
    /// round after it already counts as routine. P6-X110: the percent is the
    /// sync bar's, and while that bar is up the pill is not "Synced" either.
    #[must_use]
    pub fn sync_pill(&self, step: Option<&str>) -> (String, bool, String) {
        let Some(s) = self.sync.as_ref() else {
            return (
                crate::i18n::tr("Syncing 0 %").into_owned(),
                true,
                String::new(),
            );
        };
        if s.phase == SyncPhase::SteadyState
            && step.is_none()
            && !self.paused_scan
            && s.next_retry_secs.is_none()
            && format::routine_round(
                s.phase,
                s.height,
                s.target_height,
                s.uncovered_below,
                s.last_error.as_deref(),
            )
        {
            self.steady_seen.set(true);
        }
        // P6-X118: no check's words while a scan pass runs.
        let words = ScanContext {
            step: step.map(str::to_owned),
            pass: self.bar.pass(),
            ..ScanContext::default()
        }
        .step_words(s);
        format::sync_pill(
            s.phase,
            s.height,
            s.target_height,
            s.uncovered_below,
            s.last_error.as_deref(),
            s.next_retry_secs,
            self.paused_scan,
            words.as_deref(),
            (self.steady_seen.get() && !self.bar.space()) || self.bar.done(),
            self.bar.percent(),
        )
    }

    /// P6-X118: a restore or an import is over on its own screen. `lead`:
    /// why a Fast one scans blocks after all (P6-X151; "" = nothing to say).
    pub fn arm_scan_notice(&mut self, lead: &'static str) {
        self.scan_notice_due = true;
        self.scan_notice = false;
        self.scan_notice_lead = lead;
    }

    /// P6-X151: Core's warning came after the screen ended: a notice that is
    /// still to come (or up) says why, too.
    pub fn scan_notice_reason(&mut self, line: &'static str) {
        if self.scan_notice_due || self.scan_notice {
            self.scan_notice_lead = line;
        }
    }

    /// P6-X151: the notice's first lines ("" = none).
    #[must_use]
    pub const fn scan_notice_lead(&self) -> &'static str {
        self.scan_notice_lead
    }

    /// P6-X118: the scan notice is up.
    #[must_use]
    pub const fn scan_notice_shown(&self) -> bool {
        self.scan_notice
    }

    /// P6-X118: OK or Escape.
    pub fn close_scan_notice(&mut self) {
        self.scan_notice = false;
    }

    /// P6-X118: run the scan notice while Home is shown. It is decided once,
    /// on the first line that knows where the scan stands, and it goes when
    /// the scan it talks about is over.
    pub fn scan_notice_update(&mut self, ctx: &ScanContext) {
        let Some(s) = self.sync.as_ref() else { return };
        if self.scan_notice {
            self.scan_notice = !bar_synced(s, ctx, self.scan_state);
            return;
        }
        if !self.scan_notice_due {
            return;
        }
        let known = match s.phase {
            SyncPhase::Scanning => {
                s.height > 0
                    && s.uncovered_below.is_none()
                    && ctx.extension.is_none()
                    && ctx.fast != Some(FastRestoreStatus::Asking)
            }
            SyncPhase::SteadyState => true,
            SyncPhase::Idle | SyncPhase::Headers => false,
        };
        if known || self.paused_scan {
            self.scan_notice_due = false;
            self.scan_notice = !self.paused_scan
                && s.phase == SyncPhase::Scanning
                && s.target_height.saturating_sub(s.height) > SCAN_NOTICE_BLOCKS;
        }
    }

    /// P6-X110: run the sync bar (after each flush, and on the 200 ms tick
    /// while it is up). `ctx`: Core's process slots.
    pub fn bar_update(&mut self, ctx: &ScanContext) {
        let sync = self.sync.as_ref().filter(|_| !self.paused_scan);
        let reads_synced = self.steady_seen.get()
            && !scan_owed(self.scan_state)
            && sync.is_some_and(|s| {
                s.next_retry_secs.is_none()
                    && format::routine_round(
                        s.phase,
                        s.height,
                        s.target_height,
                        s.uncovered_below,
                        s.last_error.as_deref(),
                    )
            });
        self.bar.update(sync, ctx, self.scan_state, reads_synced);
    }

    /// P6-X110: the sync bar.
    #[must_use]
    pub const fn bar(&self) -> &SyncBar {
        &self.bar
    }

    /// P6-X110: the sync bar, mutable (a new wallet resets it; the tests and
    /// shots set its clock).
    pub const fn bar_mut(&mut self) -> &mut SyncBar {
        &mut self.bar
    }

    /// P6-X110, P6-X155: the bar's two texts: what is happening (above the
    /// bar) and the count (under it, left). The re-check's, which stand under
    /// the card otherwise, included.
    #[must_use]
    pub fn bar_lines(&self) -> (String, String) {
        let recheck = recheck_lines(self.scan_state, self.sync.as_ref());
        self.bar.lines(self.sync.as_ref(), recheck)
    }

    /// The bar's title (what is happening, above it).
    #[must_use]
    pub fn bar_title(&self) -> String {
        self.bar_lines().0
    }

    /// The bar's count (under it, left: "Block X of Y" or "").
    #[must_use]
    pub fn bar_count(&self) -> String {
        self.bar_lines().1
    }

    /// P6-X110: the bar's right text and its ", ready ..." tail.
    #[must_use]
    pub fn bar_right(&self) -> (String, String) {
        self.bar.right(self.sync.as_ref())
    }

    /// The rows' relative times need a re-format this tick (P5-FX-012 item
    /// 4): true once per minute. The 200 ms tick (`AppVm::on_auto_lock_tick`)
    /// calls it with [`unix_now`] and re-syncs the `Home` global when it
    /// returns true — the same minute never re-formats twice, and a wall
    /// clock that steps backwards (a time sync) never re-fires either: the
    /// subtitles were formatted within the last real minute, so a regression
    /// is churn without new information.
    #[must_use]
    pub fn tick_times(&mut self, now: i64) -> bool {
        let minute = now.div_euclid(60);
        if minute <= self.time_minute {
            return false;
        }
        self.time_minute = minute;
        true
    }

    /// The recent rows formatted against `now` (Unix seconds — tests pin it;
    /// the app passes [`unix_now`]). P6-X130: the formatting is the shared
    /// [`format_rows`] the Futures page's history uses too.
    #[must_use]
    pub fn rows(&self, now: i64) -> Vec<Row> {
        format_rows(&self.txs, &self.futures, self.tip, now)
    }

    /// P6-X132: a recent row's exact net, in sats (the row menu's Copy amount).
    #[must_use]
    pub fn net_of(&self, txid: &Txid) -> Option<i64> {
        self.txs
            .iter()
            .find(|t| t.txid == *txid)
            .map(|t| t.net_sats)
    }
}

/// Now, in Unix seconds (the relative-time reference; 0 when the clock is
/// broken — `relative_time` renders that as its "no time" marker).
#[must_use]
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// P6-X155 (the owner, 12-01): the re-check's words and its count apart —
/// "Checking for spent coins" above the bar, "Block X of Y" under it (the
/// count only while a `Scanning` progress with a target is in; else "").
/// `None` outside a re-check.
#[must_use]
pub fn recheck_lines(
    state: Option<ScanState>,
    sync: Option<&SyncProgress>,
) -> Option<(String, String)> {
    if state != Some(ScanState::Recheck) {
        return None;
    }
    let count = match sync {
        Some(s) if s.phase == SyncPhase::Scanning => super::sync_bar::block_count(s),
        _ => String::new(),
    };
    Some((
        crate::i18n::tr("Checking for spent coins").into_owned(),
        count,
    ))
}

/// P6-X110: the sync pill, the sync bar and the scan lines (the bar's 200 ms
/// tick writes only these; Slint repaints only what changed).
pub fn write_sync_lines(app: &App, vm: &HomeVm) {
    let g = app.global::<HomeGlobal>();
    let step = rl_core::spv::spv_sync_step();
    let (text, syncing, detail) = vm.sync_pill(step.as_deref());
    g.set_sync_text(SharedString::from(text));
    g.set_sync_detail(SharedString::from(detail));
    g.set_syncing(syncing);
    let bar = vm.bar();
    g.set_bar_space(bar.space());
    g.set_bar_percent(i32::from(bar.percent().unwrap_or(0)));
    g.set_bar_done(bar.done());
    g.set_bar_fading(bar.fading());
    let (title, count) = vm.bar_lines();
    g.set_bar_title(SharedString::from(title));
    g.set_bar_count(SharedString::from(count));
    let (right, tail) = vm.bar_right();
    g.set_bar_right(SharedString::from(right));
    g.set_bar_right_tail(SharedString::from(tail));
    // P6-X69c: the two status lines under the balance — from X69's
    // settled-state slot ONLY (the VM field `AppVm::write_home` keeps
    // current; never inferred from a timer or the balance). An empty
    // string removes the line on the screen. P6-X110: the moving words stand
    // in the bar's line while the bar is up; the note stays.
    let (note, words) = scan_note_lines(vm.scan_state(), vm.sync.as_ref());
    let words = if bar.space() { String::new() } else { words };
    g.set_scan_notice_shown(vm.scan_notice_shown());
    g.set_scan_notice_lead(SharedString::from(crate::i18n::tr_dyn(
        vm.scan_notice_lead(),
    )));
    g.set_scan_note_text(SharedString::from(note));
    g.set_scan_progress_text(SharedString::from(words));
}

/// Write the `Home` global from the VM (the balances card, the fiat line, the
/// sync pill and the rows model) — called from the app VM's sync path and
/// from the shots/tests.
pub fn sync_to_global(app: &App, vm: &HomeVm, now: i64) {
    let g = app.global::<HomeGlobal>();
    // Decision 1: Available = confirmed, Pending = unconfirmed, Locked =
    // future_locked — grouped RTM at the decimals Settings picks (P6-X37:
    // default 2, cut toward zero, never overstated).
    g.set_available_text(SharedString::from(format::browse_amount(
        vm.balances().confirmed_sats,
    )));
    g.set_pending_text(SharedString::from(format::browse_amount(
        vm.balances().unconfirmed_sats,
    )));
    g.set_locked_text(SharedString::from(format::browse_amount(
        vm.balances().future_locked_sats,
    )));
    // P6-X36 (the owner, 11-26): maturing rewards on their own line, formatted
    // as Pending and Locked are (P6-X37: at the decimals Settings picks). All
    // three lines always show ("0.00 RTM" when empty at the default 2 places),
    // so the card never jumps.
    g.set_maturing_text(SharedString::from(format::browse_amount(
        vm.balances().maturing_sats,
    )));
    // P6-X39: the figure, or the `≈ —` placeholder with its hover tip while
    // no price is available (lookups on); no line while lookups are off.
    match vm.fiat_line() {
        FiatLine::Price(p) => {
            g.set_fiat_text(SharedString::from(format::fiat_line(
                vm.balances().confirmed_sats,
                p,
            )));
            g.set_fiat_tip(SharedString::new());
            g.set_fiat_visible(true);
        }
        FiatLine::Unavailable => {
            g.set_fiat_text(SharedString::from(
                crate::i18n::tr(format::FIAT_PLACEHOLDER).into_owned(),
            ));
            g.set_fiat_tip(SharedString::from(
                crate::i18n::tr(format::FIAT_UNAVAILABLE_TIP).into_owned(),
            ));
            g.set_fiat_visible(true);
        }
        FiatLine::Unknown | FiatLine::Off => {
            g.set_fiat_text(SharedString::new());
            g.set_fiat_tip(SharedString::new());
            g.set_fiat_visible(false);
        }
    }
    // Decision 2 + Fable 020 item 4 (P5-FX-020d: one flag for both): the
    // pill's REAL state — the phase percent, a retry countdown with the
    // error in the detail line, the "incomplete: …" fact, or "Scan paused"
    // on the SAME flag that raises Home's banner; `"Synced · #h"` only in
    // SteadyState with no pause and no uncovered range — and, after the
    // session's first settled steady state, through the routine round at
    // the tip (P6-M15). P6-F014b (finding 014 item 5): the honest step —
    // while a full-block pass runs behind the tip, the runtime's slot names
    // it instead of a finished-looking percentage.
    // P6-X110: with the sync bar and the scan lines, in one place.
    write_sync_lines(app, vm);
    // P5-FX-004b (the owner D5): the paused-scan banner.
    g.set_scan_paused(vm.paused_scan());
    // P6-X80: the old-backup question (its date in the user's zone).
    match vm.held_sends() {
        Some(h) => {
            g.set_held_sends_text(SharedString::from(format::held_sends_question(
                h.count,
                h.since,
                now,
                &format::display_zone(),
            )));
            g.set_held_sends_shown(true);
        }
        None => {
            g.set_held_sends_text(SharedString::new());
            g.set_held_sends_shown(false);
        }
    }
    g.set_held_sends_busy(vm.held_answer().is_some());
    // P6-V15 (finding 024): the optional peers pill under the sync pill.
    g.set_peers_visible(vm.show_peers());
    let (text, tone, label) = format::peers_pill(vm.peers(), vm.sync());
    g.set_peers_text(SharedString::from(text));
    g.set_peers_tone(tone);
    g.set_peers_label(SharedString::from(label));
    // Decision 3: the five newest rows (already sorted + capped by the VM).
    let rows: Vec<ActivityRow> = vm.rows(now).into_iter().map(row_to_activity).collect();
    // P6-X111-f1: the same transactions are updated in place. A new model on
    // every pass rebuilt all rows and dropped the hover under a badge's tip.
    let shown = g.get_rows();
    let same = shown.row_count() == rows.len()
        && rows
            .iter()
            .zip(shown.iter())
            .all(|(new, old)| new.txid == old.txid);
    if !same {
        g.set_rows(ModelRc::new(VecModel::from(rows)));
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if shown.row_data(i).as_ref() != Some(&row) {
            shown.set_row_data(i, row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::UiFlush;
    use rl_core::Txid;
    use rl_core::api::{SyncPhase, TxStatus, TxSummary};

    /// P6-X24 (delta a5N2 F2): `Default` and `new` agree — the peers pill
    /// on, gui.toml's default since P6-W27 (gui_bench builds its VM with
    /// `default()`). Red before: the derived `Default` had it off.
    #[test]
    fn default_and_new_both_show_the_peers_pill() {
        assert!(HomeVm::new().show_peers());
        assert!(HomeVm::default().show_peers());
    }

    fn tx(id: u8, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
        TxSummary {
            txid: Txid::of(&[id]),
            height: if status == TxStatus::Unconfirmed {
                None
            } else {
                Some(100 + id as u32)
            },
            timestamp,
            status,
            net_sats: net,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        }
    }

    #[test]
    fn apply_tx_sorts_caps_and_upserts() {
        let mut vm = HomeVm::new();
        // Six rows arrive out of order: the five newest survive.
        for id in [1u8, 6, 3, 5, 2, 4] {
            vm.apply_tx(&tx(id, 1000 + i64::from(id) * 100, TxStatus::Final, 1));
        }
        assert_eq!(vm.rows(2000).len(), RECENT_LIMIT);
        // Newest first: id 6 (t=1600) leads, id 1 (t=1100) is dropped.
        let rows = vm.rows(2000);
        // P6-X37 item 7: the rows show local times (format.rs tests the
        // text in pinned zones); the order is the txids'.
        let times = format::time_settings();
        assert_eq!(
            rows.iter().map(|r| r.txid.as_str()).collect::<Vec<_>>(),
            [6u8, 5, 4, 3, 2]
                .map(|id| Txid::of(&[id]).to_display_hex())
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert_eq!(rows[0].subtitle, times.row_time(1600, 2000));
        // Upsert: id 2's tx changes status + time; it moves to the top, no dup.
        let updated = tx(2, 1999, TxStatus::Unconfirmed, -100);
        vm.apply_tx(&updated);
        let rows = vm.rows(2000);
        assert_eq!(rows.len(), RECENT_LIMIT, "upsert must not grow the list");
        assert_eq!(rows[0].txid, Txid::of(&[2]).to_display_hex());
        assert_eq!(rows[0].subtitle, times.row_time(1999, 2000));
        assert_eq!(rows[0].badge, BadgeStatus::Pending);
        // P6-X37: 100 sats at 2 decimals — never shown as 0.
        assert_eq!(rows[0].trailing, "-< 0.01 RTM");
        // Tie on timestamp: txid breaks the order deterministically
        // (ascending over the hash256 bytes — `Txid::of` is a digest, so
        // compute which side is smaller rather than assuming the seed byte).
        let mut vm2 = HomeVm::new();
        let a = Txid::of(&[9]);
        let b = Txid::of(&[7]);
        let (first, last) = if a < b { (a, b) } else { (b, a) };
        vm2.apply_tx(&tx(9, 500, TxStatus::Final, 1));
        vm2.apply_tx(&tx(7, 500, TxStatus::Final, 1));
        assert_eq!(vm2.txs[0].txid, first, "the smaller txid leads the tie");
        assert_eq!(vm2.txs[1].txid, last);
    }

    #[test]
    fn rows_format_per_decisions_1_and_3() {
        let mut vm = HomeVm::new();
        let labeled = TxSummary {
            txid: Txid::of(&[1]),
            height: Some(101),
            timestamp: 1_700_000_000,
            status: TxStatus::Confirmed,
            net_sats: 150_000_000,
            label: Some("alice".to_owned()),
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        };
        vm.apply_tx(&labeled);
        // The confirmation-count reference: under tip 2_000 the row at 101 has
        // six-plus confirmations → "Confirmed" (the bare word — the count never
        // appears after confirmation, P6-BADGE-2).
        vm.set_tip(2_000);
        let row = vm.rows(1_700_000_300).pop().expect("one row");
        assert_eq!(row.badge, BadgeStatus::Confirmed);
        assert_eq!(row.badge_label, "Confirmed", "the word, no count");
        assert!(!row.instant_locked);
        assert_eq!(row.title, "alice");
        assert_eq!(
            row.subtitle,
            format::time_settings().row_time(1_700_000_000, 1_700_000_300)
        );
        assert_eq!(row.trailing, "+1.50 RTM", "P6-X37: 2 decimals");
        // No label, zero net → the network name (an empty state, never an
        // error).
        let unlabeled = tx(2, 1, TxStatus::Final, 0);
        let vm2_row = {
            let mut v = HomeVm::new();
            v.apply_tx(&unlabeled);
            v.rows(10).pop().expect("one row")
        };
        assert_eq!(vm2_row.title, "Raptoreum");
        assert_eq!(vm2_row.trailing, "0.00 RTM");

        // Fable 031 (B4): unlabelled rows are titled by direction — a net
        // gain "Received", a net loss "Sent" (before, both read "Raptoreum").
        let title_of = |net: i64| {
            let mut v = HomeVm::new();
            v.apply_tx(&tx(3, 1, TxStatus::Final, net));
            v.rows(10).pop().expect("one row").title
        };
        assert_eq!(title_of(150_000_000), "Received");
        assert_eq!(title_of(-50_000_000), "Sent");
    }

    #[test]
    fn flush_feeds_balances_sync_and_txs_in_order() {
        let mut vm = HomeVm::new();
        vm.apply_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::Headers,
                height: 624,
                target_height: 1000,
                peers: 3,
                eta_secs: Some(60),
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            balances: Some(Balances {
                confirmed_sats: 1_250_000_000,
                unconfirmed_sats: 50_000_000,
                future_locked_sats: 200_000_000,
                maturing_sats: 0,
            }),
            tip: None,
            peers: None,
            warnings: Vec::new(),
            txs: vec![
                tx(1, 100, TxStatus::Final, 10),
                tx(2, 200, TxStatus::Unconfirmed, -5),
            ],
        });
        assert_eq!(vm.balances().confirmed_sats, 1_250_000_000);
        assert_eq!(vm.balances().unconfirmed_sats, 50_000_000);
        assert_eq!(vm.balances().future_locked_sats, 200_000_000);
        assert_eq!(vm.sync().expect("sync").height, 624);
        // Both txs applied in arrival order, newest (t=200) first.
        let rows = vm.rows(300);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].trailing, "-< 0.01 RTM");
        assert_eq!(rows[1].trailing, "+< 0.01 RTM");
    }

    #[test]
    fn fiat_set_and_clear() {
        let mut vm = HomeVm::new();
        assert!(vm.fiat().is_none());
        assert_eq!(vm.fiat_line(), &FiatLine::Unknown, "no answer yet: no line");
        // No answer yet (lookups may be off): a currency change shows nothing.
        vm.set_fiat_pending();
        assert_eq!(vm.fiat_line(), &FiatLine::Unknown);
        let usd = FiatPrice {
            price: 0.96,
            currency: "usd".into(),
        };
        vm.set_fiat_reply(true, Some(usd.clone()));
        assert_eq!(vm.fiat(), Some(&usd));
        // P6-X39: a failed lookup shows the placeholder, never an empty gap.
        vm.set_fiat_reply(true, None);
        assert!(vm.fiat().is_none());
        assert_eq!(vm.fiat_line(), &FiatLine::Unavailable);
        vm.set_fiat_pending();
        assert_eq!(vm.fiat_line(), &FiatLine::Unavailable);
        // A currency change drops the old figure for the placeholder.
        vm.set_fiat_reply(true, Some(usd));
        vm.set_fiat_pending();
        assert_eq!(vm.fiat_line(), &FiatLine::Unavailable);
        // Lookups off: no line, and a currency change keeps it hidden.
        vm.set_fiat_reply(false, None);
        assert_eq!(vm.fiat_line(), &FiatLine::Off);
        vm.set_fiat_pending();
        assert_eq!(vm.fiat_line(), &FiatLine::Off);
        // The setting could not be read (review C4): no line, no placeholder.
        vm.set_fiat_reply(true, None);
        vm.set_fiat_unknown();
        assert_eq!(vm.fiat_line(), &FiatLine::Unknown);
    }

    #[test]
    fn tick_times_fires_once_per_minute() {
        let mut vm = HomeVm::new();
        // A fresh VM sits in epoch minute 0; any real clock fires it once…
        assert!(vm.tick_times(1_261)); // minute 21 (60 * 21 = 1260)
        // …and stays quiet for the rest of that minute (the 200 ms tick
        // would otherwise re-format the subtitles five times a second).
        assert!(!vm.tick_times(1_299));
        // The next minute fires again; back inside it, it is quiet.
        assert!(vm.tick_times(1_320)); // minute 22
        assert!(!vm.tick_times(1_350));
        // A wall clock that steps backwards never re-fires (no reformat
        // churn on a time sync).
        assert!(!vm.tick_times(1_300)); // still minute 22
    }

    fn progress(phase: SyncPhase, height: u32, target: u32) -> UiFlush {
        UiFlush {
            sync: Some(SyncProgress {
                phase,
                height,
                target_height: target,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        }
    }

    /// The sync progress of the [`progress`] helper — for the pure
    /// functions that take the progress itself (P6-X69c: `scan_note_lines`).
    fn sp(phase: SyncPhase, height: u32, target: u32) -> SyncProgress {
        progress(phase, height, target)
            .sync
            .expect("the helper sets sync")
    }

    /// P6-M15 (the owner, 11-21): the session's first settled steady state
    /// latches; from then on the per-block round at the tip reads Synced
    /// (the height following the scan), and a real gap reads Syncing.
    #[test]
    fn sync_pill_latches_the_first_settled_steady_state() {
        let mut vm = HomeVm::new();
        assert_eq!(vm.sync_pill(None).0, "Syncing 0 %", "no progress yet");
        // Startup near the tip, not settled yet: Syncing as before.
        vm.apply_flush(&progress(SyncPhase::Scanning, 999, 1_000));
        assert_eq!(
            vm.sync_pill(None),
            ("Syncing 100 %".into(), true, String::new())
        );
        // Settled at the tip.
        vm.apply_flush(&progress(SyncPhase::SteadyState, 1_000, 1_000));
        assert_eq!(
            vm.sync_pill(None),
            ("Synced · #1,000".into(), false, String::new())
        );
        // A new block: the header round, then the scan round.
        vm.apply_flush(&progress(SyncPhase::Headers, 1_000, 1_001));
        assert_eq!(vm.sync_pill(None).0, "Synced · #1,000");
        vm.apply_flush(&progress(SyncPhase::Scanning, 1_001, 1_001));
        assert_eq!(
            vm.sync_pill(Some("checking 2 withheld transactions")),
            ("Synced · #1,001".into(), false, String::new()),
            "a step at the tip stays Synced"
        );
        // Back from sleep, 30 blocks behind: Syncing again.
        vm.apply_flush(&progress(SyncPhase::Scanning, 1_001, 1_031));
        assert!(vm.sync_pill(None).0.starts_with("Syncing "));
        assert!(vm.sync_pill(None).1, "the dot is the syncing colour");
    }

    /// P6-M15: a steady state that is still working (a step running) or
    /// paused does not latch — startup keeps the honest step / "Scan
    /// paused" until the wallet really settles.
    #[test]
    fn sync_pill_does_not_latch_a_busy_or_paused_steady_state() {
        let mut vm = HomeVm::new();
        vm.apply_flush(&progress(SyncPhase::SteadyState, 1_000, 1_000));
        assert_eq!(
            vm.sync_pill(Some("reading 2,638 blocks for futures and assets"))
                .0,
            "Reading 2,638 blocks for futures and assets",
            "the startup catch-up still names its work"
        );
        vm.set_paused_scan(true);
        assert_eq!(vm.sync_pill(None).0, "Scan paused");
        vm.set_paused_scan(false);
        // Neither latched: a round near the tip still reads Syncing.
        vm.apply_flush(&progress(SyncPhase::Scanning, 999, 1_000));
        assert_eq!(vm.sync_pill(None).0, "Syncing 100 %");
        // Settling for real latches it.
        vm.apply_flush(&progress(SyncPhase::SteadyState, 1_000, 1_000));
        assert_eq!(vm.sync_pill(None).0, "Synced · #1,000");
        vm.apply_flush(&progress(SyncPhase::Scanning, 1_000, 1_002));
        assert_eq!(vm.sync_pill(None).0, "Synced · #1,000");
    }

    /// P6-X69c: the note lines follow X69's settled-state slot exactly —
    /// never inferred from a timer or the balance (design §3.3, §8 item 4):
    /// - `Initial`: the plain note only (the first scan's own words belong to
    ///   the onboarding screens — X60/X63b own those);
    /// - `Recheck`: the note + the re-check's real numbers ("Checking for
    ///   spent coins, X of Y" — the cursor of the marker);
    /// - `CatchUp`: the balance IS final — no note; the transient words
    ///   "Catching up N new blocks" while new blocks are added, nothing once
    ///   caught up;
    /// - `Settled` / `None` (no scan phase in this process yet): nothing.
    #[test]
    fn scan_note_lines_follow_x69_slot() {
        use rl_core::spv::ScanState;

        // Settled and "no scan yet": nothing, whatever the numbers say.
        assert_eq!(
            scan_note_lines(Some(ScanState::Settled), None),
            (String::new(), String::new())
        );
        assert_eq!(scan_note_lines(None, None), (String::new(), String::new()));
        assert_eq!(
            scan_note_lines(
                Some(ScanState::Settled),
                Some(&sp(SyncPhase::Scanning, 10, 20))
            ),
            (String::new(), String::new()),
            "settled beats any leftover scanning numbers"
        );

        // Initial: the note only.
        assert_eq!(
            scan_note_lines(Some(ScanState::Initial), None),
            (UNSETTLED_NOTE.to_owned(), String::new())
        );
        assert_eq!(
            scan_note_lines(
                Some(ScanState::Initial),
                Some(&sp(SyncPhase::Scanning, 1_000, 1_000_000))
            ),
            (UNSETTLED_NOTE.to_owned(), String::new()),
            "no progress words on Home while the first scan runs"
        );

        // Recheck: the note + the real numbers (the cursor of the marker,
        // from the re-check's per-batch progress).
        assert_eq!(
            scan_note_lines(
                Some(ScanState::Recheck),
                Some(&sp(SyncPhase::Scanning, 12_345, 31_000_000))
            ),
            (
                UNSETTLED_NOTE.to_owned(),
                "Checking for spent coins\nBlock 12,345 of 31,000,000".to_owned()
            )
        );
        // No progress flushed yet (or a stale steady-state one before the
        // first re-check batch): the words without numbers — never a lie.
        assert_eq!(
            scan_note_lines(Some(ScanState::Recheck), None),
            (
                UNSETTLED_NOTE.to_owned(),
                "Checking for spent coins".to_owned()
            )
        );
        assert_eq!(
            scan_note_lines(
                Some(ScanState::Recheck),
                Some(&sp(SyncPhase::SteadyState, 31_000_000, 31_000_000))
            ),
            (
                UNSETTLED_NOTE.to_owned(),
                "Checking for spent coins".to_owned()
            ),
            "a stale steady-state flush carries no cursor"
        );

        // CatchUp: the balance is final — no note; the transient words while
        // new blocks are added (N = the gap), nothing once caught up.
        assert_eq!(
            scan_note_lines(
                Some(ScanState::CatchUp),
                Some(&sp(SyncPhase::Scanning, 30_999_950, 31_000_000))
            ),
            (String::new(), "Catching up 50 new blocks".to_owned())
        );
        // X69c review C1: a one-block gap reads in the singular.
        assert_eq!(
            scan_note_lines(
                Some(ScanState::CatchUp),
                Some(&sp(SyncPhase::Scanning, 30_999_999, 31_000_000))
            ),
            (String::new(), "Catching up 1 new block".to_owned())
        );
        assert_eq!(
            scan_note_lines(
                Some(ScanState::CatchUp),
                Some(&sp(SyncPhase::Scanning, 31_000_000, 31_000_000))
            ),
            (String::new(), String::new()),
            "caught up: no words"
        );
        assert_eq!(
            scan_note_lines(
                Some(ScanState::CatchUp),
                Some(&sp(SyncPhase::SteadyState, 31_000_000, 31_000_000))
            ),
            (String::new(), String::new())
        );
        assert_eq!(
            scan_note_lines(Some(ScanState::CatchUp), None),
            (String::new(), String::new())
        );
    }

    /// P6-X69c: the VM carries X69's slot value (`None` before any scan
    /// phase ran in the process — a node-less app never shows the note);
    /// the app polls the slot into it on every home write.
    #[test]
    fn scan_state_defaults_none_and_the_setter_flips_it() {
        use rl_core::spv::ScanState;
        let mut vm = HomeVm::new();
        assert_eq!(vm.scan_state(), None);
        vm.set_scan_state(Some(ScanState::Recheck));
        assert_eq!(vm.scan_state(), Some(ScanState::Recheck));
        assert_eq!(
            scan_note_lines(vm.scan_state(), Some(&sp(SyncPhase::Scanning, 5, 10))),
            (
                UNSETTLED_NOTE.to_owned(),
                "Checking for spent coins\nBlock 5 of 10".to_owned()
            )
        );
    }
}
