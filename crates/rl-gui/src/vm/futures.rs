//! Futures screen (P5-B1-4, PLAN §7.2): incoming and outgoing future locks
//! with the unlock rule in words and a countdown (Fable 040).
//!
//! The VM holds the `Core::futures` locks, the latest tip (the height
//! countdown reference) and the wall-clock time (the time countdown
//! reference, ticked by the screen's Timer). Direction is the lock's own
//! [`rl_core::api::FutureDirection`] (P6-FUT-1): `Outgoing` rows are futures
//! this wallet sent for another address (the recipient is shown, short form
//! with the full address on hover) and `Incoming` rows are our locked coins
//! (as before). Formatting lives here and in [`super::format`] (the
//! countdown itself — P5-B1-2); no logic in `ui/screens/futures.slint`
//! (PLAN §7 rule 1).
//!
//! "Ready" is `FutureLock::spendable` — Core's flag, never recomputed here
//! (Fable 040). While `confirmed_height` is `None` the row shows "waiting
//! for confirmation" with no countdown (the format helper decides).
//!
//! P6-X130: below the two lock lists the screen also shows the page's
//! futures **history** — this wallet's type-7 transactions (received and
//! sent futures), newest first, the newest 100, read with
//! `HistoryQuery { futures_history: true, .. }`. The rows are formatted by
//! the SAME `home::format_rows` Home's recent activity uses (no second
//! formatter): badge, date, label, signed amount, row tip. They clear on
//! lock like the two lock lists do.

use rl_core::api::{FutureDirection, FutureLock, RewardTag, TxSummary};

use crate::vm::{format, home, router::Screen};
use crate::{App, FutureRow, Futures as FuturesGlobal};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// One row of the screen (the VM formats; the screen binds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuturesRowView {
    /// The locked amount ("1.5 RTM").
    pub amount: String,
    /// The recipient in short form (`"RM8DtK…Qg5UFh"`) — an outgoing row
    /// only; `""` for incoming (the coin pays one of our own addresses).
    pub recipient: String,
    /// The recipient's full display address — an outgoing row only; the
    /// screen shows it on hover. `""` for incoming.
    pub recipient_full: String,
    /// The unlock rule in words ([`rule_text`]).
    pub rule: String,
    /// The countdown text ([`format::countdown`] — "Spendable" from the flag).
    pub countdown: String,
}

/// The screen view: the two lock sections plus the futures history
/// (P6-X130).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FuturesView {
    /// Locks paying this wallet (`FutureDirection::Incoming`).
    pub incoming: Vec<FuturesRowView>,
    /// Futures this wallet sent for another address
    /// (`FutureDirection::Outgoing`; P6-FUT-1).
    pub outgoing: Vec<FuturesRowView>,
    /// P6-X130: the page's futures history rows — this wallet's type-7
    /// transactions, newest first (the read caps at [`HISTORY_LIMIT`]),
    /// formatted by the shared [`home::format_rows`] (the same rows Home's
    /// recent activity shows).
    pub history: Vec<home::Row>,
}

/// How many rows the page's "Recent activity" shows (P6-X130; five since the
/// owner's rc3f: the whole list is Activity's, with only futures on).
pub const HISTORY_LIMIT: usize = 5;

/// The screen VM (P5-B1-4): the locks (each carrying its
/// [`FutureDirection`] and, for outgoing rows, its recipient), the tip and
/// the wall clock. P6-X130: plus the page's futures history.
#[derive(Debug)]
pub struct FuturesVm {
    /// The route this screen occupies.
    _screen: Screen,
    /// The ledger's future locks (`Core::futures`, Core's txid order).
    locks: Vec<FutureLock>,
    /// P6-X130: the page's futures history — this wallet's type-7
    /// transactions (received AND sent futures), newest first, the read
    /// capped at [`HISTORY_LIMIT`]. Cleared on lock like the lock lists.
    history: Vec<TxSummary>,
    /// The last seen tip height (the height-countdown reference).
    tip_height: Option<u32>,
    /// The wall-clock time in Unix seconds (the time-countdown reference).
    now: i64,
    /// The last view written to the global (identical views are not re-written).
    last_view: FuturesView,
}

impl FuturesVm {
    /// A fresh screen VM (the wall clock starts now).
    #[must_use]
    pub fn new() -> Self {
        Self {
            _screen: Screen::Futures,
            locks: Vec::new(),
            history: Vec::new(),
            tip_height: None,
            now: home::unix_now(),
            last_view: FuturesView::default(),
        }
    }

    /// The locks (the fetch result's shape; the node-less UI tests feed the
    /// same data straight in).
    pub fn set_locks(&mut self, locks: Vec<FutureLock>) {
        self.locks = locks;
    }

    /// P6-X130: the page's futures history (newest first — the read already
    /// caps at [`HISTORY_LIMIT`]; the cap is kept here too so a longer feed
    /// can never overflow the screen's "the newest 100").
    pub fn set_history(&mut self, rows: Vec<TxSummary>) {
        let mut capped = rows;
        capped.truncate(HISTORY_LIMIT);
        self.history = capped;
    }

    /// P6-X130: a wallet lock empties the page's rows — the two lock lists
    /// AND the history (the same as the other pages: locked, nothing on
    /// screen). Re-entering the page after unlock re-reads everything.
    pub fn on_lock(&mut self) {
        self.locks.clear();
        self.history.clear();
    }

    /// The latest tip (the height-countdown reference; a `Tip` flush).
    pub fn set_tip(&mut self, height: u32) {
        self.tip_height = Some(height);
    }

    /// A wall-clock tick (the screen's Timer, decision 1). Returns whether
    /// the second advanced — the caller syncs the global only then.
    pub fn tick(&mut self, now: i64) -> bool {
        if now <= self.now {
            return false;
        }
        self.now = now;
        true
    }

    /// Pin the wall-clock reference (deterministic tests; the same value the
    /// Timer would pass).
    pub fn set_now(&mut self, now: i64) {
        self.now = now;
    }

    /// The last seen tip height.
    #[must_use]
    pub fn tip_height(&self) -> Option<u32> {
        self.tip_height
    }

    /// The two lock sections plus the futures history (Core keeps every future
    /// we sent: one that is unlocked is no lock any more, so only the history
    /// shows it; Core's txid order
    /// preserved within each; the split is the lock's own
    /// [`FutureDirection`] — P6-FUT-1. P6-X130: the history rows are the
    /// shared [`home::format_rows`]).
    #[must_use]
    pub fn view(&self) -> FuturesView {
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        for l in &self.locks {
            let sent = matches!(l.direction, FutureDirection::Outgoing);
            if sent && !is_locked(l, self.tip_height, self.now) {
                continue;
            }
            // An outgoing row is a future WE sent for another address: name
            // the recipient (short form + full for hover); incoming rows pay
            // one of our own addresses and carry none.
            let (recipient, recipient_full) = match &l.recipient {
                Some(addr) => (recipient_short(addr), addr.clone()),
                None => (String::new(), String::new()),
            };
            let row = FuturesRowView {
                // P6-X37: a browsed amount, at the decimals in force.
                amount: format::browse_amount(l.amount_sats),
                recipient,
                recipient_full,
                rule: rule_text(l),
                countdown: format::countdown(l, self.tip_height, self.now),
            };
            if sent {
                outgoing.push(row);
            } else {
                incoming.push(row);
            }
        }
        FuturesView {
            incoming,
            outgoing,
            history: home::format_rows(&self.history, &self.locks, self.tip_height, self.now),
        }
    }
}

impl Default for FuturesVm {
    fn default() -> Self {
        Self::new()
    }
}

/// The recipient's short display form (P6-FUT-2): the first six and the last
/// six characters around an ellipsis — `RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh`
/// becomes `RM8DtK…Qg5UFh` (the row's line; the full address shows on
/// hover). Addresses under 14 characters are returned unchanged (shortening
/// them would hide more than it saves).
#[must_use]
pub fn recipient_short(addr: &str) -> String {
    let chars: Vec<char> = addr.chars().collect();
    if chars.len() < 14 {
        return addr.to_owned();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 6..].iter().collect();
    format!("{head}…{tail}")
}

/// The unlock rule in words (decision 1 + Fable 040: both triggers count
/// from the confirming block — "N blocks after confirmation" / "a time after
/// confirmation", or both, "whichever comes first").
#[must_use]
pub fn rule_text(lock: &FutureLock) -> String {
    let maturity = lock.maturity.filter(|m| *m >= 0);
    let lock_time = lock.lock_time.filter(|t| *t >= 0);
    match (maturity, lock_time) {
        (Some(m), Some(t)) => crate::i18n::tr_args(
            "Unlocks {} or {} after confirmation (whichever comes first)",
            &[
                format::blocks_word(i64::from(m)).as_str(),
                duration_word(i64::from(t)).as_str(),
            ],
        ),
        (Some(m), None) => crate::i18n::tr_args(
            "Unlocks {} after confirmation",
            &[format::blocks_word(i64::from(m)).as_str()],
        ),
        (None, Some(t)) => crate::i18n::tr_args(
            "Unlocks {} after confirmation",
            &[duration_word(i64::from(t)).as_str()],
        ),
        (None, None) => crate::i18n::tr("Locked (no unlock rule)").into_owned(),
    }
}

/// A non-negative second count in words for the rule line: `"45 s"`,
/// `"12 min"`, `"3 h 20 min"`, `"2 d 4 h"` (the same units as
/// [`format::humanize_secs`], minus its `"in "` prefix).
#[must_use]
pub fn duration_word(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        return format!("{s} s");
    }
    if s < 3600 {
        return crate::i18n::tr_args("{} min", &[&(s / 60).to_string()]);
    }
    if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        return if m == 0 {
            format!("{h} h")
        } else {
            crate::i18n::tr_args("{} h {} min", &[&h.to_string(), &m.to_string()])
        };
    }
    let d = s / 86_400;
    let h = (s % 86_400) / 3600;
    if h == 0 {
        format!("{d} d")
    } else {
        format!("{d} d {h} h")
    }
}

// ── Future badges (P6-X76b) ─────────────────────────────────────────────────

/// The block-time estimate (Raptoreum's 2-minute target — the same rate the
/// Futures page's [`super::format::countdown`] converts at).
pub const BLOCK_SECS: i64 = 120;

/// The badge words of a locked future.
pub const LOCKED_LABEL: &str = "Future locked";

/// The badge words of an unlocked future.
pub const UNLOCKED_LABEL: &str = "Future unlocked";

/// One future's lock badge, pre-formatted (the VM formats; the `.slint`
/// binds): Activity rows, Home's recent rows and the transaction detail
/// (P6-X76b). `Default` (every field empty/false) = the tx is no future.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FutureBadge {
    /// Still locked: the closed padlock. `false` = the open one.
    pub locked: bool,
    /// The detail badge's words ([`LOCKED_LABEL`] / [`UNLOCKED_LABEL`]).
    pub label: String,
    /// The time left while locked, the Detail screen's long text:
    /// `"unlocks in ~9 blocks (~18 min)"`, `"unlocks in ~3 h 20 min"`, or
    /// before confirmation the long after-confirmation sentence (`"unlocks
    /// 10 blocks or 1 h after confirmation (whichever comes first)"`).
    /// `"locked"` once the tx is confirmed but no estimate exists yet.
    /// `""` once unlocked.
    pub time_left: String,
    /// The ROWS' badge word (P6-X111), the pill in the countdown slot:
    /// `"Unlocked"` once matured; while locked `"Locked: 10 blocks"`,
    /// `"Locked: 1 h"`, both triggers `"Locked: 10 blocks / 1 h"` before
    /// confirmation and the NEARER trigger's count while confirmed
    /// (`"Locked: 9 blocks"`, `"Locked: 45 min"`); bare `"Locked"` when no
    /// estimate exists yet. The detail keeps [`FutureBadge::time_left`].
    pub word: String,
}

/// The ONE badge of a history row (P6-X111): Home's and Activity's rows both
/// ask here. `Default` (an empty kind) = a normal payment, no badge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowBadge {
    /// `"future"` (the lock), `"mined"` (the pickaxe), `"node"` (the server).
    pub kind: &'static str,
    /// The pill's words.
    pub word: String,
    /// `"future"` only: the coin is matured (the open lock).
    pub unlocked: bool,
    /// The long sentence the badge shows on hover (P6-X111-f1): a future's is
    /// the detail's own ([`FutureBadge::time_left`]; an unlocked coin we sent
    /// has none, its label stands in).
    pub tip: String,
}

/// The row's badge: a future's lock wins over a reward tag (the unlock state
/// is what the row needs first); a coinbase that pays both the miner's and a
/// node's share reads as the pickaxe (one pill per row — the detail names
/// both).
#[must_use]
pub fn row_badge(
    lock: Option<&FutureLock>,
    reward: Option<RewardTag>,
    tip: Option<u32>,
    now: i64,
) -> RowBadge {
    if let Some(l) = lock {
        let b = badge(l, tip, now);
        return RowBadge {
            kind: "future",
            word: b.word,
            unlocked: !b.locked,
            tip: if b.time_left.is_empty() {
                b.label
            } else {
                b.time_left
            },
        };
    }
    let (kind, word, tip) = match reward {
        Some(RewardTag::Mined) => (
            "mined",
            crate::i18n::tr("Mined").into_owned(),
            crate::i18n::tr("A mining reward.").into_owned(),
        ),
        Some(RewardTag::MinedAndNode) => (
            "mined",
            crate::i18n::tr("Mined").into_owned(),
            crate::i18n::tr("A mining reward and a smartnode reward.").into_owned(),
        ),
        Some(RewardTag::Node) => (
            "node",
            crate::i18n::tr("Node reward").into_owned(),
            crate::i18n::tr("A smartnode reward.").into_owned(),
        ),
        None => return RowBadge::default(),
    };
    RowBadge {
        kind,
        word: word.to_owned(),
        unlocked: false,
        tip: tip.to_owned(),
    }
}

/// The badge for `lock` at the latest `tip` and the wall clock `now` (Unix
/// seconds).
///
/// **Locked or unlocked.** Incoming (our own locked coin): Core's
/// [`FutureLock::spendable`] — the ledger's one rule (`future_mature`),
/// never recomputed here (Fable 040). Outgoing (a future this wallet sent
/// for another address): Core keeps `spendable` false (the coin belongs to
/// the recipient), so the badge runs the same rule on the same inputs —
/// display only, no send or balance reads it. Core 458a069
/// `validateFutureCoin` (`consensus/tx_verify.cpp:109-111`, quoted by
/// P6-X76a): `canSpend = isBlockMature || isTimeMature` — either trigger
/// unlocks, whichever comes first.
///
/// **Time left** mirrors [`super::format::countdown`] (the Futures page's
/// own arithmetic — the same inputs, the same trigger choice, at
/// [`BLOCK_SECS`] per block), so the two screens show the same count. A
/// count at zero while the lock still holds (a stale lock list, or a clock
/// behind the newest header) reads as the smallest step — one block, one
/// minute — never "~0". Before confirmation the badge says how long AFTER
/// confirmation it unlocks (no estimate exists yet).
#[must_use]
pub fn badge(lock: &FutureLock, tip: Option<u32>, now: i64) -> FutureBadge {
    if !is_locked(lock, tip, now) {
        // The detail keeps the rows' established word for a mature INCOMING
        // coin (the green "Spendable" the row's slot already showed — the
        // owner's words stay). An outgoing future pays the recipient, so the
        // wallet has nothing left to count: no word. The ROW badge word is
        // the same either way: an outgoing future keeps the same badge.
        let time_left = if matches!(lock.direction, FutureDirection::Incoming) {
            crate::i18n::tr("Spendable").into_owned()
        } else {
            String::new()
        };
        return FutureBadge {
            locked: false,
            label: crate::i18n::tr(UNLOCKED_LABEL).into_owned(),
            time_left,
            word: crate::i18n::tr("Unlocked").into_owned(),
        };
    }
    let (time_left, word) = match left(lock, tip, now) {
        Some(Left::Blocks(b)) => (
            crate::i18n::tr_args(
                "unlocks in ~{} (~{})",
                &[
                    format::blocks_word(b).as_str(),
                    duration_word(b * BLOCK_SECS).as_str(),
                ],
            ),
            // P6-X111: the row's pill says the state with the count — the
            // nearer trigger when both are running.
            crate::i18n::tr_args("Locked: {}", &[format::blocks_word(b).as_str()]),
        ),
        Some(Left::Secs(s)) => (
            crate::i18n::tr_args("unlocks in ~{}", &[duration_word(s).as_str()]),
            crate::i18n::tr_args("Locked: {}", &[duration_word(s).as_str()]),
        ),
        // No estimate yet. The after-confirmation words only for an
        // UNCONFIRMED tx (review C4) — a confirmed one with no trigger to
        // count reads bare "Locked" (Core would fire the block trigger on
        // confirmation, so this is the unknown-tip corner).
        None => {
            if lock.confirmed_height.is_none() {
                (after_confirmation(lock), locked_rule_word(lock))
            } else {
                (
                    crate::i18n::tr("locked").into_owned(),
                    crate::i18n::tr("Locked").into_owned(),
                )
            }
        }
    };
    FutureBadge {
        locked: true,
        label: crate::i18n::tr(LOCKED_LABEL).into_owned(),
        time_left,
        word,
    }
}

/// Thousands-separates a number (`1458817` → `"1,458,817"`) — the detail's
/// "Block height: N" line: Raptoreum's mainnet heights run six digits, and
/// grouped they read at a glance.
#[must_use]
pub fn group_digits(n: u32) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Whether `lock` is still locked at `tip` / `now` (see [`badge`]): Core's
/// flag for our own coin; the same rule on the same inputs for an outgoing
/// one (the block trigger counts from the confirming block — the spend
/// lands in the NEXT block, so `tip + 1 - height`; the time trigger only
/// while the confirming block's time is known — the ledger's `future_mature`
/// gating, mirrored by [`super::format::countdown`]).
fn is_locked(lock: &FutureLock, tip: Option<u32>, now: i64) -> bool {
    match lock.direction {
        FutureDirection::Incoming => !lock.spendable,
        FutureDirection::Outgoing => {
            let Some(height) = lock.confirmed_height else {
                return true; // not in a block yet: never mature
            };
            let block = lock.maturity.filter(|m| *m >= 0).is_some_and(|m| {
                tip.is_some_and(|t| {
                    i64::from(t).saturating_add(1) - i64::from(height) >= i64::from(m)
                })
            });
            let time = lock.lock_time.filter(|l| *l >= 0).is_some_and(|l| {
                lock.confirmed_time
                    .is_some_and(|ct| now.saturating_sub(ct) >= i64::from(l))
            });
            !(block || time)
        }
    }
}

/// What a locked future has left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// Blocks (at least one).
    Blocks(i64),
    /// Seconds (at least one minute).
    Secs(i64),
}

/// The trigger that comes first, or `None` before confirmation (or when
/// neither count can be made: no tip for a block trigger, no confirming
/// time for a time one). Mirrors [`super::format::countdown`]'s trigger
/// choice exactly (its doc: whichever comes first, blocks estimated at
/// [`BLOCK_SECS`] a block); the zero-clamping differs on purpose — a
/// count at zero while the lock still holds reads as the smallest step
/// (see [`badge`]).
fn left(lock: &FutureLock, tip: Option<u32>, now: i64) -> Option<Left> {
    let height = lock.confirmed_height?;
    // Raw counts clamped at zero — the SAME arithmetic
    // ([`super::format::countdown`] runs this too: it clamps to zero
    // BEFORE the choice, because a zero count must never flip the winner;
    // the guard test pins the agreement). The block count is
    // `maturity - (tip + 1 - confirming_height)`: the spend lands in the
    // NEXT block (review C3, the ledger's `future_mature` gate). A count
    // at zero (or below) while the lock still holds reads as the smallest
    // step at DISPLAY time — `Left::Blocks(b.max(1))` below, the same
    // `b.max(1)` the countdown's display applies; neither screen shows "0".
    let blocks =
        lock.maturity.filter(|m| *m >= 0).zip(tip).map(|(m, t)| {
            (i64::from(m) - (i64::from(t).saturating_add(1) - i64::from(height))).max(0)
        });
    let secs = lock
        .lock_time
        .filter(|l| *l >= 0)
        .zip(lock.confirmed_time)
        .map(|(l, ct)| (i64::from(l) - now.saturating_sub(ct.max(0))).max(0));
    match (blocks, secs) {
        // The time trigger converted at the block rate, compared the way
        // the countdown does (`secs / 120 < blocks`, the tie to blocks).
        // The display floors (one block, one minute — a stale list must
        // never read "~0") are applied AFTER the choice, so a zero count
        // can never flip the winner.
        (Some(b), Some(s)) if s.div_euclid(BLOCK_SECS) < b => Some(Left::Secs(s.max(60))),
        (Some(b), _) => Some(Left::Blocks(b.max(1))),
        (None, Some(s)) => Some(Left::Secs(s.max(60))),
        (None, None) => None,
    }
}

/// The badge's unconfirmed line: how long AFTER confirmation the future
/// unlocks (the same rule words as [`rule_text`], lowercase for the
/// time-left slot).
fn after_confirmation(lock: &FutureLock) -> String {
    let maturity = lock.maturity.filter(|m| *m >= 0);
    let lock_time = lock.lock_time.filter(|t| *t >= 0);
    match (maturity, lock_time) {
        (Some(m), Some(t)) => crate::i18n::tr_args(
            "unlocks {} or {} after confirmation (whichever comes first)",
            &[
                format::blocks_word(i64::from(m)).as_str(),
                duration_word(i64::from(t)).as_str(),
            ],
        ),
        (Some(m), None) => crate::i18n::tr_args(
            "unlocks {} after confirmation",
            &[format::blocks_word(i64::from(m)).as_str()],
        ),
        (None, Some(t)) => crate::i18n::tr_args(
            "unlocks {} after confirmation",
            &[duration_word(i64::from(t)).as_str()],
        ),
        (None, None) => crate::i18n::tr("locked").into_owned(),
    }
}

/// The rows' badge word for a locked future while confirmed with no count
/// yet ([`badge`]'s `"Locked"`), and for an UNCONFIRMED one: how long AFTER
/// confirmation it unlocks, in the pill's form — `"Locked: 10 blocks / 1 h"`
/// (both triggers), `"Locked: 10 blocks"`, `"Locked: 1 h"`; neither trigger
/// reads bare `"Locked"`.
fn locked_rule_word(lock: &FutureLock) -> String {
    let maturity = lock.maturity.filter(|m| *m >= 0);
    let lock_time = lock.lock_time.filter(|t| *t >= 0);
    match (maturity, lock_time) {
        (Some(m), Some(t)) => crate::i18n::tr_args(
            "Locked: {} / {}",
            &[
                format::blocks_word(i64::from(m)).as_str(),
                duration_word(i64::from(t)).as_str(),
            ],
        ),
        (Some(m), None) => {
            crate::i18n::tr_args("Locked: {}", &[format::blocks_word(i64::from(m)).as_str()])
        }
        (None, Some(t)) => {
            crate::i18n::tr_args("Locked: {}", &[duration_word(i64::from(t)).as_str()])
        }
        (None, None) => crate::i18n::tr("Locked").into_owned(),
    }
}

/// The confirmations a mined tx has (P6-X76b item 2 — the detail's
/// `"Confirmations: N"`): `tip - height + 1`, the SAME count the status
/// badge folds into `"Unconfirmed n/6"` ([`super::format::status_badge`]).
/// `None` while the tx is in no block or the tip is unknown.
#[must_use]
pub fn confirmations(height: Option<u32>, tip: Option<u32>) -> Option<u64> {
    match (height, tip) {
        (Some(h), Some(t)) if t >= h => Some(u64::from(t - h + 1)),
        _ => None,
    }
}

/// Write the `Futures` global from the VM state (the rows of both lock
/// sections plus the futures history — P6-X130). An identical view is not
/// re-written (the Timer ticks often).
pub fn sync_to_global(app: &App, vm: &mut FuturesVm) {
    let v = vm.view();
    if v == vm.last_view {
        return;
    }
    let g = app.global::<FuturesGlobal>();
    g.set_incoming(rows_model(&v.incoming));
    g.set_outgoing(rows_model(&v.outgoing));
    // P6-X130: the history rows (the same ActivityRow Home binds).
    let history = v
        .history
        .iter()
        .cloned()
        .map(crate::vm::home::row_to_activity)
        .collect::<Vec<_>>();
    g.set_history(ModelRc::new(slint::VecModel::from(history)));
    vm.last_view = v;
}

fn rows_model(rows: &[FuturesRowView]) -> ModelRc<FutureRow> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|r| FutureRow {
                amount: SharedString::from(r.amount.as_str()),
                recipient: SharedString::from(r.recipient.as_str()),
                recipient_full: SharedString::from(r.recipient_full.as_str()),
                rule: SharedString::from(r.rule.as_str()),
                countdown: SharedString::from(r.countdown.as_str()),
            })
            .collect::<Vec<_>>(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Txid;
    use rl_core::api::FutureDirection;

    fn txid(n: u8) -> Txid {
        let mut b = [0u8; 32];
        b[31] = n;
        Txid::from_stored(b)
    }

    fn lock(
        tx: u8,
        amount_sats: u64,
        maturity: Option<i32>,
        lock_time: Option<i32>,
        confirmed_height: Option<u32>,
        confirmed_time: Option<i64>,
        spendable: bool,
    ) -> FutureLock {
        FutureLock {
            txid: txid(tx),
            amount_sats,
            maturity,
            lock_time,
            confirmed_height,
            confirmed_time,
            spendable,
            direction: FutureDirection::Incoming,
            recipient: None,
        }
    }

    fn vm_with(locks: Vec<FutureLock>, tip: Option<u32>, now: i64) -> FuturesVm {
        let mut vm = FuturesVm::new();
        vm.set_locks(locks);
        if let Some(t) = tip {
            vm.set_tip(t);
        }
        vm.set_now(now);
        vm
    }

    /// A history row for the VM test (P6-X130): a mined future.
    fn tx(id: u8, timestamp: i64, net: i64) -> TxSummary {
        TxSummary {
            txid: txid(id),
            height: Some(100 + id as u32),
            timestamp,
            status: rl_core::api::TxStatus::Confirmed,
            net_sats: net,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        }
    }

    /// P6-X130: three history rows in → three rows out, in the feed's order
    /// (newest first); a wallet lock empties them (the same as the lock
    /// lists).
    #[test]
    fn history_rows_round_trip_and_lock_clears() {
        let mut vm = FuturesVm::new();
        // Three futures, newest first (the read's order): 3, 2, 1.
        vm.set_history(vec![
            tx(3, 1_700_000_003, 100),
            tx(2, 1_700_000_002, -200),
            tx(1, 1_700_000_001, 300),
        ]);
        let v = vm.view();
        assert_eq!(v.history.len(), 3, "three rows in, three out");
        let got: Vec<String> = v.history.iter().map(|r| r.txid.clone()).collect();
        let want: Vec<String> = [3u8, 2, 1]
            .iter()
            .map(|n| txid(*n).to_display_hex())
            .collect();
        assert_eq!(got, want, "newest first, in the feed's order");

        // A wallet lock empties the page's history (like the lock lists).
        vm.on_lock();
        assert!(vm.view().history.is_empty(), "lock clears the history");
    }

    /// An outgoing lock fixture (P6-FUT-2): a future sent FOR another
    /// address — direction Outgoing, its recipient set, never spendable.
    fn outgoing(
        tx: u8,
        amount_sats: u64,
        maturity: Option<i32>,
        lock_time: Option<i32>,
        confirmed_height: Option<u32>,
        confirmed_time: Option<i64>,
        recipient: &str,
    ) -> FutureLock {
        FutureLock {
            txid: txid(tx),
            amount_sats,
            maturity,
            lock_time,
            confirmed_height,
            confirmed_time,
            spendable: false,
            direction: FutureDirection::Outgoing,
            recipient: Some(recipient.to_owned()),
        }
    }

    // ── rule text (decision 1) ───────────────────────────────────────────────

    #[test]
    fn rule_text_height_only() {
        let l = lock(
            1,
            100_000_000,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(rule_text(&l), "Unlocks 10 blocks after confirmation");
    }

    /// P5-A3-F1 decision 5: the singular form (the old code said
    /// "Unlocks 1 blocks …").
    #[test]
    fn rule_text_singular_block() {
        let l = lock(
            1,
            100_000_000,
            Some(1),
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(rule_text(&l), "Unlocks 1 block after confirmation");
        let l = lock(
            1,
            100_000_000,
            Some(1),
            Some(7200),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(
            rule_text(&l),
            "Unlocks 1 block or 2 h after confirmation (whichever comes first)"
        );
    }

    #[test]
    fn rule_text_time_only() {
        let l = lock(
            1,
            100_000_000,
            None,
            Some(7200),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(rule_text(&l), "Unlocks 2 h after confirmation");
    }

    #[test]
    fn rule_text_both_triggers() {
        let l = lock(
            1,
            100_000_000,
            Some(10),
            Some(7200),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(
            rule_text(&l),
            "Unlocks 10 blocks or 2 h after confirmation (whichever comes first)"
        );
    }

    #[test]
    fn rule_text_no_trigger() {
        let l = lock(
            1,
            100_000_000,
            None,
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(rule_text(&l), "Locked (no unlock rule)");
    }

    #[test]
    fn duration_word_units() {
        assert_eq!(duration_word(45), "45 s");
        assert_eq!(duration_word(60), "1 min");
        assert_eq!(duration_word(7200), "2 h");
        assert_eq!(duration_word(5400), "1 h 30 min");
        assert_eq!(duration_word(93_600), "1 d 2 h");
        assert_eq!(duration_word(86_400), "1 d");
        assert_eq!(duration_word(-5), "0 s");
    }

    // ── countdowns (Fable 040: from the confirming block; the flag decides) ──

    #[test]
    fn height_countdown_from_tip() {
        // confirmed 100, maturity 10, tip 105 → 4 blocks left (the spend
        // lands in the NEXT block — review C3).
        let vm = vm_with(
            vec![lock(
                1,
                150_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
                false,
            )],
            Some(105),
            1_700_001_000,
        );
        let v = vm.view();
        assert_eq!(v.incoming.len(), 1);
        assert_eq!(v.incoming[0].countdown, "in 4 blocks");
        assert_eq!(v.incoming[0].amount, "1.50 RTM");
    }

    #[test]
    fn unconfirmed_lock_waits() {
        let vm = vm_with(
            vec![lock(1, 100_000_000, Some(5), None, None, None, false)],
            Some(105),
            1_700_001_000,
        );
        let v = vm.view();
        assert_eq!(v.incoming[0].countdown, "waiting for confirmation");
        assert_eq!(v.incoming[0].rule, "Unlocks 5 blocks after confirmation");
    }

    #[test]
    fn time_countdown_from_wall_clock() {
        // lock_time 7200, confirmed at 1_700_000_000, now 1_700_001_800
        // (1800 s elapsed) → 5400 s left = 1 h 30 min.
        let vm = vm_with(
            vec![lock(
                1,
                100_000_000,
                None,
                Some(7200),
                Some(100),
                Some(1_700_000_000),
                false,
            )],
            Some(105),
            1_700_001_800,
        );
        let v = vm.view();
        assert_eq!(v.incoming[0].countdown, "in 1 h 30 min");
        assert_eq!(v.incoming[0].rule, "Unlocks 2 h after confirmation");
    }

    #[test]
    fn spendable_never_recomputed() {
        // Tip past maturity — the flag still says no → no "Spendable". The
        // stale count reads as the smallest step (review C3: never "0
        // blocks" for a coin the ledger keeps locked).
        let vm = vm_with(
            vec![lock(
                1,
                100_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
                false,
            )],
            Some(150),
            1_700_001_000,
        );
        assert_eq!(vm.view().incoming[0].countdown, "in 1 block");
        // …and the flag says yes → "Spendable", whatever the tip.
        let vm = vm_with(
            vec![lock(
                1,
                100_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
                true,
            )],
            Some(101),
            1_700_001_000,
        );
        assert_eq!(vm.view().incoming[0].countdown, "Spendable");
    }

    #[test]
    fn badge_left_floors_at_one_block() {
        // Review C3, the `left()` half: at the maturity boundary the raw
        // count is zero while Core's flag is still stale — the badge's time
        // left reads the smallest step, never "~0 blocks" (the SAME floor
        // the Futures page's countdown shows, so the screens agree).
        let l = lock(
            1,
            100_000_000,
            Some(3),
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        // confirmed 100, maturity 3, tip 102: raw 3 − (102 + 1 − 100) = 0 → 1.
        let b = badge(&l, Some(102), 1_700_000_000);
        assert!(b.locked);
        assert_eq!(b.time_left, "unlocks in ~1 block (~2 min)");
        // P6-X111: the row's pill says the state with the count.
        assert_eq!(b.word, "Locked: 1 block");
        // One tip earlier the count is honest: raw 1.
        assert_eq!(
            badge(&l, Some(101), 1_700_000_000).time_left,
            "unlocks in ~1 block (~2 min)"
        );
    }

    // ── the incoming/outgoing split (P6-FUT-2: the direction field) ─────────

    #[test]
    fn outgoing_is_the_direction_field() {
        let vm = vm_with(
            vec![
                // Our own future send → outgoing (the recipient is named).
                outgoing(
                    1,
                    200_000_000,
                    Some(10),
                    None,
                    Some(100),
                    Some(1_700_000_000),
                    "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
                ),
                // Their lock pays us → incoming.
                lock(
                    2,
                    150_000_000,
                    None,
                    Some(7200),
                    Some(100),
                    Some(1_700_000_000),
                    false,
                ),
                // A self future stays incoming (one Incoming row — P6-FUT-1).
                lock(
                    3,
                    50_000_000,
                    Some(1),
                    None,
                    Some(100),
                    Some(1_700_000_000),
                    false,
                ),
            ],
            Some(105),
            1_700_001_000,
        );
        let v = vm.view();
        assert_eq!(v.outgoing.len(), 1, "only the Outgoing row lands there");
        assert_eq!(v.outgoing[0].amount, "2.00 RTM");
        assert_eq!(v.incoming.len(), 2);
        assert_eq!(v.incoming[0].amount, "1.50 RTM");
        assert_eq!(v.incoming[1].amount, "0.50 RTM");
    }

    #[test]
    fn outgoing_row_carries_the_recipient() {
        let vm = vm_with(
            vec![outgoing(
                1,
                200_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
                "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
            )],
            Some(105),
            1_700_001_000,
        );
        let v = vm.view();
        assert_eq!(v.outgoing[0].recipient, "RM8DtK…Qg5UFh", "short form");
        assert_eq!(
            v.outgoing[0].recipient_full, "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
            "the full address for hover"
        );
        assert_eq!(v.outgoing[0].countdown, "in 4 blocks"); // 10 − (105 + 1 − 100), review C3
    }

    #[test]
    fn incoming_row_has_no_recipient() {
        let vm = vm_with(
            vec![lock(
                1,
                150_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
                false,
            )],
            Some(105),
            1_700_001_000,
        );
        let v = vm.view();
        assert_eq!(v.incoming[0].recipient, "", "");
        assert_eq!(v.incoming[0].recipient_full, "", "");
    }

    #[test]
    fn recipient_short_form() {
        assert_eq!(
            recipient_short("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh"),
            "RM8DtK…Qg5UFh"
        );
        // Under 14 characters: unchanged.
        assert_eq!(recipient_short("RMyShortAddr"), "RMyShortAddr");
        // Exactly 14: shortened (head 6 + ellipsis + tail 6).
        assert_eq!(recipient_short("12345678901234"), "123456…901234");
    }

    #[test]
    fn tick_reports_second_advances() {
        let mut vm = FuturesVm::new();
        vm.set_now(100);
        assert!(!vm.tick(100), "the same second is no change");
        assert!(vm.tick(101));
        assert_eq!(vm.view().incoming.len(), 0);
    }

    // ── the lock badge (P6-X76b) ────────────────────────────────────────────

    #[test]
    fn badge_locked_incoming_shows_blocks_and_time_left() {
        // maturity 10 confirmed at height 100, tip 104 → 5 blocks left — the
        // spend lands in the NEXT block (review C3; the SAME count the
        // Futures page's countdown shows).
        let l = lock(
            1,
            100,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        let b = badge(&l, Some(104), 1_700_000_000);
        assert!(b.locked);
        assert_eq!(b.label, LOCKED_LABEL);
        assert_eq!(b.time_left, "unlocks in ~5 blocks (~10 min)");
        // P6-X111: the row's pill — state with the count.
        assert_eq!(b.word, "Locked: 5 blocks");
    }

    #[test]
    fn badge_flips_to_unlocked_when_core_says_spendable() {
        let mut l = lock(
            1,
            100,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert!(badge(&l, Some(109), 1_700_000_000).locked);
        // Core's flag flips (the ledger re-reads at the new tip): the badge
        // follows it — never recomputed.
        l.spendable = true;
        let b = badge(&l, Some(109), 1_700_000_000);
        assert!(!b.locked);
        assert_eq!(b.label, UNLOCKED_LABEL);
        // The rows' established word for a mature incoming coin.
        assert_eq!(b.time_left, "Spendable");
        // P6-X111: the row's pill reads the state only — one word, once
        // unlocked (an outgoing future keeps the same badge).
        assert_eq!(b.word, "Unlocked");
    }

    #[test]
    fn badge_outgoing_runs_cores_rule_for_display_only() {
        // P6-X76a: Core keeps an outgoing lock's `spendable` false forever
        // (the coin pays the recipient); the badge runs validateFutureCoin's
        // `block || time` on the same inputs. maturity 10 confirmed at 100:
        // the spend lands at height 110 — locked at tip 108, unlocked at 109.
        let o = outgoing(
            2,
            100,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
            "RMxRecipient",
        );
        let at_108 = badge(&o, Some(108), 1_700_000_000);
        assert!(at_108.locked);
        // The SAME count the Futures page's countdown shows at tip 108
        // (`10 − (108 + 1 − 100)` — the mirror, not the Core-rule distance).
        assert_eq!(at_108.time_left, "unlocks in ~1 block (~2 min)");
        assert!(!badge(&o, Some(109), 1_700_000_000).locked);
        // The time trigger unlocks too (either comes first): confirmed 300 s
        // ago, lock_time 300 → mature at this `now`.
        let ot = outgoing(
            3,
            100,
            Some(10),
            Some(300),
            Some(100),
            Some(1_700_000_000),
            "RMxR",
        );
        // The time trigger unlocks too (either comes first): confirmed 300 s
        // ago, lock_time 300 — the boundary is inclusive (Core: `>=`).
        assert!(badge(&ot, Some(100), 1_700_000_299).locked);
        assert!(!badge(&ot, Some(100), 1_700_000_300).locked);
        // Not in a block yet: locked whatever the tip.
        let unb = outgoing(4, 100, Some(1), None, None, None, "RMxR");
        assert!(badge(&unb, Some(999), 1_700_000_000).locked);
        assert_eq!(
            badge(&unb, Some(999), 1_700_000_000).time_left,
            "unlocks 1 block after confirmation"
        );
    }

    #[test]
    fn badge_time_trigger_wins_when_sooner() {
        // Both triggers: 90 blocks left, but only 10 min of lock time →
        // the SOONER one shows (Core: either unlock fires).
        let l = lock(
            5,
            100,
            Some(100),
            Some(1200),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        // confirmed 600 s ago → 600 s of the 1200 s left.
        let b = badge(&l, Some(110), 1_700_000_600);
        assert!(b.locked);
        assert_eq!(b.time_left, "unlocks in ~10 min");
        // P6-X111: the nearer trigger's count in the row's pill.
        assert_eq!(b.word, "Locked: 10 min");
        // A LONGER time trigger (6 h): the block count is the sooner one —
        // it shows (89 blocks ≈ 2 h 58 min beats the 5 h 50 min of lock time
        // left — review C3 counts from the NEXT block).
        let lb = lock(
            6,
            100,
            Some(100),
            Some(21600),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        assert_eq!(
            badge(&lb, Some(110), 1_700_000_600).time_left,
            "unlocks in ~89 blocks (~2 h 58 min)"
        );
    }

    #[test]
    fn badge_unconfirmed_shows_after_confirmation() {
        let l = lock(6, 100, Some(10), None, None, None, false);
        let b = badge(&l, Some(104), 1_700_000_000);
        assert!(b.locked);
        // The Detail keeps the long sentence; the row's pill says the rule
        // compactly (P6-X111).
        assert_eq!(b.time_left, "unlocks 10 blocks after confirmation");
        assert_eq!(b.word, "Locked: 10 blocks");
        // Time-only: the duration word.
        let t = lock(7, 100, None, Some(3600), None, None, false);
        assert_eq!(
            badge(&t, Some(104), 1_700_000_000).time_left,
            "unlocks 1 h after confirmation"
        );
        assert_eq!(badge(&t, Some(104), 1_700_000_000).word, "Locked: 1 h");
        // Both: the rule words, lowercase, "whichever comes first".
        let both = lock(8, 100, Some(10), Some(3600), None, None, false);
        assert_eq!(
            badge(&both, Some(104), 1_700_000_000).time_left,
            "unlocks 10 blocks or 1 h after confirmation (whichever comes first)"
        );
        assert_eq!(
            badge(&both, Some(104), 1_700_000_000).word,
            "Locked: 10 blocks / 1 h"
        );
        // No trigger at all: bare "Locked" (no estimate exists yet).
        let none = lock(9, 100, None, None, None, None, false);
        assert_eq!(badge(&none, Some(104), 1_700_000_000).word, "Locked");
    }

    /// P6-X111: the one badge per row — a normal payment has none, a reward
    /// tag picks the pickaxe or the server, a future's lock wins over a tag.
    #[test]
    fn row_badge_words_per_kind() {
        let rb = |lock: Option<&FutureLock>, reward| {
            let b = row_badge(lock, reward, Some(104), 1_700_000_000);
            (b.kind, b.word, b.unlocked)
        };
        assert_eq!(rb(None, None), ("", String::new(), false));
        let mined = ("mined", "Mined".to_owned(), false);
        assert_eq!(rb(None, Some(RewardTag::Mined)), mined);
        assert_eq!(rb(None, Some(RewardTag::MinedAndNode)), mined);
        assert_eq!(
            rb(None, Some(RewardTag::Node)),
            ("node", "Node reward".to_owned(), false)
        );
        let mut l = lock(6, 100, Some(10), None, None, None, false);
        let locked = ("future", "Locked: 10 blocks".to_owned(), false);
        assert_eq!(rb(Some(&l), Some(RewardTag::Node)), locked);
        l.spendable = true;
        assert_eq!(rb(Some(&l), None), ("future", "Unlocked".to_owned(), true));
    }

    /// P6-X111-f1: the badge's long sentence. A future's is the detail's own;
    /// an unlocked coin we sent has none there, so the badge's label says it.
    #[test]
    fn row_badge_sentences_per_kind() {
        let tip = |lock: Option<&FutureLock>, reward| {
            row_badge(lock, reward, Some(104), 1_700_000_000).tip
        };
        assert_eq!(tip(None, None), "");
        assert_eq!(tip(None, Some(RewardTag::Mined)), "A mining reward.");
        assert_eq!(tip(None, Some(RewardTag::Node)), "A smartnode reward.");
        assert_eq!(
            tip(None, Some(RewardTag::MinedAndNode)),
            "A mining reward and a smartnode reward."
        );
        let mut l = lock(6, 100, Some(10), Some(3_600), None, None, false);
        assert_eq!(
            tip(Some(&l), Some(RewardTag::Node)),
            badge(&l, Some(104), 1_700_000_000).time_left
        );
        assert_eq!(
            tip(Some(&l), None),
            "unlocks 10 blocks or 1 h after confirmation (whichever comes first)"
        );
        l.confirmed_height = Some(100);
        assert_eq!(tip(Some(&l), None), "unlocks in ~5 blocks (~10 min)");
        l.spendable = true;
        assert_eq!(tip(Some(&l), None), "Spendable");
        let mut sent = outgoing(7, 100, Some(1), None, Some(100), None, "R");
        assert_eq!(tip(Some(&sent), None), "Future unlocked");
        sent.maturity = Some(10);
        assert_eq!(tip(Some(&sent), None), "unlocks in ~5 blocks (~10 min)");
    }

    #[test]
    fn badge_zero_counts_read_as_the_smallest_step() {
        // A stale list (the flag not re-read yet) would compute zero left —
        // the badge never says "~0": one block / one minute.
        let l = lock(
            9,
            100,
            Some(10),
            Some(60),
            Some(100),
            Some(1_700_000_000),
            false,
        );
        let b = badge(&l, Some(200), 1_700_090_000);
        assert!(b.locked);
        assert_eq!(b.time_left, "unlocks in ~1 block (~2 min)");
        assert_eq!(b.word, "Locked: 1 block");
    }

    #[test]
    fn badge_mirrors_the_futures_page_countdown_choice() {
        // The "don't fork" guard: across a grid of the two triggers, the
        // badge's LEFT-TRIGGER choice matches the Futures page's own
        // countdown (super::format::countdown) — the same inputs, the same
        // winner — and, while neither count is stale, the same numbers.
        for maturity in [0i32, 1, 10, 120] {
            for lock_time in [None, Some(600i32), Some(1200)] {
                for (height, tip) in [(100u32, 100u32), (100, 104), (100, 110)] {
                    for now_age in [0i64, 300, 900] {
                        let ct = 1_700_000_000i64;
                        let now = ct + now_age;
                        let l = FutureLock {
                            txid: txid(31),
                            amount_sats: 1,
                            maturity: Some(maturity),
                            lock_time,
                            confirmed_height: Some(height),
                            confirmed_time: Some(ct),
                            spendable: false,
                            direction: FutureDirection::Incoming,
                            recipient: None,
                        };
                        let cd = format::countdown(&l, Some(tip), now);
                        let left = left(&l, Some(tip), now);
                        let is_blocks_cd = cd.starts_with("in ") && cd.contains("block");
                        let is_secs_cd = cd.starts_with("in ") && !is_blocks_cd;
                        match left {
                            Some(Left::Blocks(_)) => {
                                assert!(
                                    is_blocks_cd,
                                    "maturity {maturity}, lock_time {lock_time:?}, \
                                     tip {tip}, age {now_age}: countdown said {cd:?}"
                                );
                            }
                            Some(Left::Secs(_)) => {
                                assert!(
                                    is_secs_cd,
                                    "maturity {maturity}, lock_time {lock_time:?}, \
                                     tip {tip}, age {now_age}: countdown said {cd:?}"
                                );
                            }
                            None => assert!(
                                !is_blocks_cd && !is_secs_cd,
                                "no estimate expected (maturity {maturity}, lock_time \
                                 {lock_time:?}, tip {tip}, age {now_age}); countdown \
                                 said {cd:?}"
                            ),
                        }
                        // While the counts are honest (not clamped), the NUMBERS
                        // agree: "in N blocks" ⇔ Left::Blocks(N).
                        if let Some(Left::Blocks(n)) = left
                            && let Some(cd_n) =
                                cd.strip_prefix("in ").and_then(|r| r.split(' ').next())
                            && cd_n.parse::<i64>().is_ok_and(|p| p > 0)
                        {
                            assert_eq!(n, cd_n.parse::<i64>().expect("checked"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn confirmations_match_the_status_badge_count() {
        assert_eq!(confirmations(Some(100), Some(104)), Some(5));
        assert_eq!(confirmations(Some(100), Some(100)), Some(1));
        assert_eq!(confirmations(None, Some(100)), None, "unmined: no count");
        assert_eq!(confirmations(Some(100), None), None, "no tip: no count");
        assert_eq!(
            confirmations(Some(110), Some(100)),
            None,
            "the tx out-runs the tip (stale): no count"
        );
    }
}
