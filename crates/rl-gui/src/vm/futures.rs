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

use rl_core::api::{FutureDirection, FutureLock};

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

/// The screen view: the two sections (incoming, outgoing).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FuturesView {
    /// Locks paying this wallet (`FutureDirection::Incoming`).
    pub incoming: Vec<FuturesRowView>,
    /// Futures this wallet sent for another address
    /// (`FutureDirection::Outgoing`; P6-FUT-1).
    pub outgoing: Vec<FuturesRowView>,
}

/// The screen VM (P5-B1-4): the locks (each carrying its
/// [`FutureDirection`] and, for outgoing rows, its recipient), the tip and
/// the wall clock.
#[derive(Debug)]
pub struct FuturesVm {
    /// The route this screen occupies.
    _screen: Screen,
    /// The ledger's future locks (`Core::futures`, Core's txid order).
    locks: Vec<FutureLock>,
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

    /// The two sections (Core's txid order preserved within each; the
    /// split is the lock's own [`FutureDirection`] — P6-FUT-1).
    #[must_use]
    pub fn view(&self) -> FuturesView {
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        for l in &self.locks {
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
            if matches!(l.direction, FutureDirection::Outgoing) {
                outgoing.push(row);
            } else {
                incoming.push(row);
            }
        }
        FuturesView { incoming, outgoing }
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
        (Some(m), Some(t)) => format!(
            "Unlocks {} or {} after confirmation (whichever comes first)",
            format::blocks_word(i64::from(m)),
            duration_word(i64::from(t))
        ),
        (Some(m), None) => format!(
            "Unlocks {} after confirmation",
            format::blocks_word(i64::from(m))
        ),
        (None, Some(t)) => format!("Unlocks {} after confirmation", duration_word(i64::from(t))),
        (None, None) => "Locked (no unlock rule)".to_owned(),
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
        return format!("{} min", s / 60);
    }
    if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        return if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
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

/// Write the `Futures` global from the VM state (the rows of both sections).
/// An identical view is not re-written (the Timer ticks often).
pub fn sync_to_global(app: &App, vm: &mut FuturesVm) {
    let v = vm.view();
    if v == vm.last_view {
        return;
    }
    let g = app.global::<FuturesGlobal>();
    g.set_incoming(rows_model(&v.incoming));
    g.set_outgoing(rows_model(&v.outgoing));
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
        // confirmed 100, maturity 10, tip 105 → 5 blocks left.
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
        assert_eq!(v.incoming[0].countdown, "in 5 blocks");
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
        // Tip past maturity — the flag still says no → no "Spendable".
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
        assert_eq!(vm.view().incoming[0].countdown, "in 0 blocks");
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
        assert_eq!(v.outgoing[0].countdown, "in 5 blocks");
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
}
