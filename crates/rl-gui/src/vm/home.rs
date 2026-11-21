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
//! on `TxChanged`, never collapsed). `fiat_price` lands through
//! [`HomeVm::set_fiat`] (decision 1: fiat only when a price was returned).

use rl_core::api::{Balances, FiatPrice, SyncProgress, TxStatus, TxSummary};

use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{ActivityRow, App, BadgeStatus, Home as HomeGlobal};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::activity::ActivityVm;
use super::format;

/// How many recent-activity rows the home shows (decision 3).
pub const RECENT_LIMIT: usize = 5;

/// One recent-activity row, pre-formatted (the VM formats; the `.slint` binds).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The badge colour + word ([`badge_of`]).
    pub badge: BadgeStatus,
    /// Extra badge text (e.g. a confirmation count); empty = the status word.
    pub badge_label: String,
    /// The counterparty title (the user label, or the network name).
    pub title: String,
    /// The relative-time subtitle ([`format::relative_time`]).
    pub subtitle: String,
    /// The signed net amount ([`format::net_amount`]).
    pub trailing: String,
}

/// `TxStatus` → the KitBadge status (PLAN §6.3 wording: "Pending" for the
/// unconfirmed, "Instant", "Confirmed n", "Final", plus the contract-change
/// states Unverified/Conflicted/Dropped — each badge variant exists for one).
#[must_use]
pub fn badge_of(status: TxStatus) -> BadgeStatus {
    match status {
        TxStatus::Unverified => BadgeStatus::Unverified,
        TxStatus::Unconfirmed => BadgeStatus::Pending,
        TxStatus::Instant => BadgeStatus::Instant,
        TxStatus::Confirmed => BadgeStatus::Confirmed,
        TxStatus::Final => BadgeStatus::Final,
        TxStatus::Conflicted => BadgeStatus::Conflicted,
        TxStatus::Dropped => BadgeStatus::Dropped,
    }
}

/// The home view model: the latest balances + sync progress, the last known
/// fiat price and the recent rows (upserted per `TxChanged`, sorted
/// (timestamp desc, txid), capped at [`RECENT_LIMIT`] — decision 3).
#[derive(Default)]
pub struct HomeVm {
    /// The latest `Balances` (zero until the first event / snapshot).
    balances: Balances,
    /// The latest `SyncProgress` (none until the first sync / snapshot).
    sync: Option<SyncProgress>,
    /// The last `fiat_price` result (`None` = the fiat line stays hidden —
    /// decision 1).
    fiat: Option<FiatPrice>,
    /// The last seen tip height (the "Confirmed n" badge reference — P5-B1-R
    /// finding 3: the Home rows match Activity's badges).
    tip: Option<u32>,
    /// The recent rows' raw data, sorted (timestamp desc, txid), capped.
    txs: Vec<TxSummary>,
    /// The minute bucket of the last relative-time re-format (P5-FX-012
    /// item 4): the 200 ms tick re-formats the rows' subtitles only when
    /// the minute changes — five rewrites a second would be pure churn.
    time_minute: i64,
    /// The ONE scan-paused flag (P5-FX-020d: 004b's `paused_scan` absorbs
    /// 020b's separate `scan_paused` — the banner and the pill must agree).
    /// Raised when a restore/import cancel keeps the wallet (the scan
    /// PAUSED, never stopped — P5-FX-004b, Michael D5) and the app converges
    /// on Home; cleared by the banner's Resume or when the resumed scan
    /// settles (`AppVm::handle_flush`). It also feeds the sync pill: a
    /// paused scan exits to `SteadyState`, so without the flag the pill
    /// would read "Synced" for a paused wallet (Fable 020 item 4).
    paused_scan: bool,
}

impl HomeVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Home;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (zero balances, no sync, no fiat, no rows).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// The last known fiat price (`None` = the fiat line is hidden).
    #[must_use]
    pub fn fiat(&self) -> Option<&FiatPrice> {
        self.fiat.as_ref()
    }

    /// Apply one pump flush: the latest balances + sync, then EVERY `TxChanged`
    /// in arrival order (decision 3).
    pub fn apply_flush(&mut self, flush: &UiFlush) {
        if let Some(b) = flush.balances {
            self.balances = b;
        }
        if let Some(ref s) = flush.sync {
            self.sync = Some(s.clone());
        }
        if let Some(t) = flush.tip {
            self.tip = Some(t.height);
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

    /// Store a `fiat_price` result (`None` clears the fiat line — decision 1:
    /// hidden when no price).
    pub fn set_fiat(&mut self, price: Option<FiatPrice>) {
        self.fiat = price;
    }

    /// Whether the wallet's scan is paused — the ONE flag behind BOTH the
    /// "Scan paused — Resume" banner (P5-FX-004b, Michael D5) and the pill's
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
    /// the app passes [`unix_now`]). Confirmed rows carry the same
    /// `"Confirmed n"` badge label as Activity (P5-B1-R finding 3: the tip is
    /// the reference; [`ActivityVm::confirmations`] is the shared helper).
    #[must_use]
    pub fn rows(&self, now: i64) -> Vec<Row> {
        self.txs
            .iter()
            .map(|t| Row {
                badge: badge_of(t.status),
                badge_label: if t.status == TxStatus::Confirmed {
                    ActivityVm::confirmations(t.height, self.tip)
                } else {
                    String::new()
                },
                title: format::row_title(&t.label, t.net_sats, None),
                subtitle: format::relative_time(t.timestamp, now),
                trailing: format::net_amount(t.net_sats),
            })
            .collect()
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

/// Write the `Home` global from the VM (the balances card, the fiat line, the
/// sync pill and the rows model) — called from the app VM's sync path and
/// from the shots/tests.
pub fn sync_to_global(app: &App, vm: &HomeVm, now: i64) {
    let g = app.global::<HomeGlobal>();
    // Decision 1: Available = confirmed, Pending = unconfirmed, Locked =
    // future_locked — RTM with 8 decimals, trailing zeros trimmed, grouped.
    g.set_available_text(SharedString::from(format::amount_string(
        vm.balances().confirmed_sats,
    )));
    g.set_pending_text(SharedString::from(format::amount_string(
        vm.balances().unconfirmed_sats,
    )));
    g.set_locked_text(SharedString::from(format::amount_string(
        vm.balances().future_locked_sats,
    )));
    match vm.fiat() {
        Some(p) => {
            g.set_fiat_text(SharedString::from(format::fiat_line(
                vm.balances().confirmed_sats,
                p,
            )));
            g.set_fiat_visible(true);
        }
        None => {
            g.set_fiat_text(SharedString::new());
            g.set_fiat_visible(false);
        }
    }
    // Decision 2 + Fable 020 item 4 (P5-FX-020d: one flag for both): the
    // pill's REAL state — the phase percent, a retry countdown with the
    // error in the detail line, the "incomplete: …" fact, or "Scan paused"
    // on the SAME flag that raises Home's banner; `"Synced · #h"` only in
    // SteadyState with no pause and no uncovered range.
    match vm.sync() {
        Some(s) => {
            // P6-F014b (finding 014 item 5): the honest step — while a
            // full-block pass runs, the runtime's slot names it and the
            // pill shows it instead of a finished-looking percentage.
            let step = rl_core::spv::spv_sync_step();
            let (text, syncing, detail) = format::sync_pill(
                s.phase,
                s.height,
                s.target_height,
                s.uncovered_below,
                s.last_error.as_deref(),
                s.next_retry_secs,
                vm.paused_scan(),
                step.as_deref(),
            );
            g.set_sync_text(SharedString::from(text));
            g.set_sync_detail(SharedString::from(detail));
            g.set_syncing(syncing);
        }
        None => {
            g.set_sync_text(SharedString::from("Syncing 0 %"));
            g.set_sync_detail(SharedString::new());
            g.set_syncing(true);
        }
    }
    // P5-FX-004b (Michael D5): the paused-scan banner.
    g.set_scan_paused(vm.paused_scan());
    // Decision 3: the five newest rows (already sorted + capped by the VM).
    let rows: Vec<ActivityRow> = vm
        .rows(now)
        .into_iter()
        .map(|r| ActivityRow {
            badge_status: r.badge,
            badge_label: SharedString::from(r.badge_label),
            title: SharedString::from(r.title),
            subtitle: SharedString::from(r.subtitle),
            trailing: SharedString::from(r.trailing),
        })
        .collect();
    g.set_rows(ModelRc::new(VecModel::from(rows)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::UiFlush;
    use rl_core::Txid;
    use rl_core::api::{SyncPhase, TxStatus, TxSummary};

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
        }
    }

    #[test]
    fn badge_of_maps_every_status() {
        assert_eq!(badge_of(TxStatus::Unverified), BadgeStatus::Unverified);
        assert_eq!(badge_of(TxStatus::Unconfirmed), BadgeStatus::Pending);
        assert_eq!(badge_of(TxStatus::Instant), BadgeStatus::Instant);
        assert_eq!(badge_of(TxStatus::Confirmed), BadgeStatus::Confirmed);
        assert_eq!(badge_of(TxStatus::Final), BadgeStatus::Final);
        assert_eq!(badge_of(TxStatus::Conflicted), BadgeStatus::Conflicted);
        assert_eq!(badge_of(TxStatus::Dropped), BadgeStatus::Dropped);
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
        assert_eq!(
            rows.iter().map(|r| r.subtitle.as_str()).collect::<Vec<_>>(),
            [
                "6 min ago",
                "8 min ago",
                "10 min ago",
                "11 min ago",
                "13 min ago"
            ]
        );
        // Upsert: id 2's tx changes status + time; it moves to the top, no dup.
        let updated = tx(2, 1999, TxStatus::Unconfirmed, -100);
        vm.apply_tx(&updated);
        let rows = vm.rows(2000);
        assert_eq!(rows.len(), RECENT_LIMIT, "upsert must not grow the list");
        assert_eq!(rows[0].subtitle, "just now");
        assert_eq!(rows[0].badge, BadgeStatus::Pending);
        assert_eq!(rows[0].trailing, "-0.000001 RTM");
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
        };
        vm.apply_tx(&labeled);
        let row = vm.rows(1_700_000_300).pop().expect("one row");
        assert_eq!(row.badge, BadgeStatus::Confirmed);
        assert_eq!(row.title, "alice");
        assert_eq!(row.subtitle, "5 min ago");
        assert_eq!(row.trailing, "+1.5 RTM");
        // No label, zero net → the network name (an empty state, never an
        // error).
        let unlabeled = tx(2, 1, TxStatus::Final, 0);
        let vm2_row = {
            let mut v = HomeVm::new();
            v.apply_tx(&unlabeled);
            v.rows(10).pop().expect("one row")
        };
        assert_eq!(vm2_row.title, "Raptoreum");
        assert_eq!(vm2_row.trailing, "0 RTM");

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
        assert_eq!(rows[0].trailing, "-0.00000005 RTM");
        assert_eq!(rows[1].trailing, "+0.0000001 RTM");
    }

    #[test]
    fn fiat_set_and_clear() {
        let mut vm = HomeVm::new();
        assert!(vm.fiat().is_none());
        vm.set_fiat(Some(FiatPrice {
            price: 0.96,
            currency: "usd".into(),
        }));
        assert!(vm.fiat().is_some());
        vm.set_fiat(None);
        assert!(vm.fiat().is_none(), "a failed price hides the line");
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
}
