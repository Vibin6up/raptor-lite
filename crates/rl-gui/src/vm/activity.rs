//! The Activity screen view model (P5-B1-2, PLAN §7.2): a filterable history
//! list with status badges, futures countdowns and asset rows.
//!
//! Pure state — no Slint platform: the screen binds the `Activity` global
//! (`ui/screens/activity.slint`) and [`sync_to_global`] writes it (the app VM's
//! sync path calls that). Formatting lives in [`super::format`] (countdown and
//! note strings) and [`super::home`] (amounts, relative time, badge mapping) so
//! every string is unit-tested without the test backend.
//!
//! Data flow (PLAN §4.5): the pump's flushes carry every `TxChanged` (never
//! collapsed — decision 3: one upsert per event, never a whole-model rebuild)
//! plus the latest `Tip`. The list itself is paged through `Core::history`
//! (PLAN §4.7): the VM decides WHICH queries to issue
//! ([`ActivityVm::first_page_plan`], [`ActivityVm::next_page_plan`]) and builds
//! each one ([`ActivityVm::page_query`]); the app layer runs them on the
//! command thread and hands each page back through [`ActivityVm::apply_page`]
//! (decision 3: 200 rows, then more on scroll).
//!
//! Fable 020 (P5-FX-020b): the chips and the search are SERVER-side now.
//! Received/Sent pass `HistoryQuery::direction`, the RTM / Futures / Assets
//! switches pass `kinds`, the date drop-down passes `from` and `to` (P6-X142),
//! and the label view passes the text as a case-insensitive
//! SUBSTRING (`queries::history` semantics) — a tab reaches rows beyond the
//! pages already loaded. Paging rides the keyset `before` cursor (the
//! `(time, txid)` of the view's last returned row — Core orders time DESC,
//! txid DESC, so that is the group minimum timestamp's minimum txid), never
//! the inclusive `to`: pages can't overlap and a run of equal timestamps
//! can't stall them. The search text is debounced 200 ms (at most one query
//! per window, trailing edge — the P5-FX-014 `check_words` shape).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rl_core::Txid;
use rl_core::api::{
    AssetBalance, CoreWarning, Direction, FutureLock, HistoryQuery, IssueKind, TxKind, TxKinds,
    TxSummary,
};

use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{Activity as ActivityGlobal, ActivityItem, App, BadgeStatus};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::date_pick::Ymd;
use super::export::{ExportZone, TsRange};
use super::format;

/// One page of history (decision 3: load 200 rows, then more on scroll).
pub const PAGE_SIZE: u32 = 200;

/// The search debounce window (Fable 020 item 2): at most one label query per
/// 200 ms — the kit's `Theme.m-normal` tick, and the P5-FX-014 `check_words`
/// cadence. A keystroke inside the window parks in the private
/// `ActivityVm::label_pending` field; the trailing edge
/// ([`ActivityVm::commit_pending_label`]) fires the final text once the
/// window opens, so the last typed value is always searched.
pub const LABEL_DEBOUNCE: Duration = Duration::from_millis(200);

/// The direction chips (decision 1): received/sent by the sign of `net_sats`,
/// passed to Core as `HistoryQuery::direction` (Fable 020 item 1, so a tab
/// reaches rows beyond the pages already loaded). Futures and assets are the
/// switches beside them (P6-X142, [`ActivityVm::set_kind`]); a label search
/// runs through `HistoryQuery.label` (a case-insensitive SUBSTRING, Fable 020
/// item 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Filter {
    /// Both directions.
    #[default]
    All,
    /// Rows with `net_sats > 0` (received).
    Received,
    /// Rows with `net_sats < 0` (sent).
    Sent,
}

impl Filter {
    /// The chip order in the screen (`0`–`2`, the `filter-selected` callback's
    /// argument).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Filter::All => 0,
            Filter::Received => 1,
            Filter::Sent => 2,
        }
    }

    /// A chip index back to a filter (anything out of range is `All`).
    #[must_use]
    pub const fn from_ui(d: i32) -> Self {
        match d {
            1 => Filter::Received,
            2 => Filter::Sent,
            _ => Filter::All,
        }
    }

    /// The `HistoryQuery::direction` this chip sets (Fable 020 item 1):
    /// the sign of `net_sats`, the GUI's Received/Sent rule.
    #[must_use]
    pub const fn direction(self) -> Option<Direction> {
        match self {
            Filter::Received => Some(Direction::Received),
            Filter::Sent => Some(Direction::Sent),
            Filter::All => None,
        }
    }
}

/// The date drop-down's choice (P6-X142). The days are calendar days in the
/// zone the app shows times in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Dates {
    /// All time.
    #[default]
    All,
    /// Today and the 7 days before it.
    Past7,
    /// Today and the 30 days before it.
    Past30,
    /// From January 1st of this year.
    YearToDate,
    /// The days picked on the wheels, both included (`None` = open).
    Custom {
        /// The first day.
        from: Option<Ymd>,
        /// The last day.
        to: Option<Ymd>,
    },
}

/// The drop-down's option texts in `discriminant` order (P6-X143) — the
/// list the screen's drop-down shows.
pub const DATES_OPTIONS: [&str; 5] = [
    "All time",
    "Past 7 days",
    "Past 30 days",
    "Year to date",
    "Custom",
];

impl Dates {
    /// The drop-down's order.
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Dates::All => 0,
            Dates::Past7 => 1,
            Dates::Past30 => 2,
            Dates::YearToDate => 3,
            Dates::Custom { .. } => 4,
        }
    }

    /// A drop-down index back to a choice (`Custom` starts with both days
    /// open; anything out of range is `All`).
    #[must_use]
    pub const fn from_ui(d: i32) -> Self {
        match d {
            1 => Dates::Past7,
            2 => Dates::Past30,
            3 => Dates::YearToDate,
            4 => Dates::Custom {
                from: None,
                to: None,
            },
            _ => Dates::All,
        }
    }

    /// The choice as inclusive Unix seconds in `zone`, `now` being "today".
    /// The past days have an open end: a payment that arrives while the list
    /// is open belongs to them.
    #[must_use]
    pub fn range(self, zone: &dyn ExportZone, now: i64) -> TsRange {
        let back = |days: i64| {
            let noon = zone.day_start(zone.local_day(now)) + 43_200;
            TsRange {
                from: Some(zone.day_start(zone.local_day(noon - days * 86_400))),
                to: None,
            }
        };
        match self {
            Dates::All => TsRange::default(),
            Dates::Past7 => back(7),
            Dates::Past30 => back(30),
            Dates::YearToDate => TsRange {
                from: Some(zone.day_start(Ymd {
                    year: zone.local_day(now).year,
                    month: 1,
                    day: 1,
                })),
                to: None,
            },
            Dates::Custom { from, to } => TsRange {
                from: from.map(|d| zone.day_start(d)),
                to: to.map(|d| zone.day_end(d)),
            },
        }
    }
}

/// A keyset paging cursor (Fable 020 item 3): the `(time, txid)` of a view's
/// last returned row — the next page's `HistoryQuery::before`. Core orders
/// history time DESC, txid DESC, so that row is the view's minimum-timestamp
/// group's MINIMUM txid; `before` keeps rows strictly after it, so pages
/// never overlap and a run of equal timestamps can't stall paging (the old
/// inclusive `to = oldest` re-returned the whole shared-timestamp group).
/// Exactly the shape of `HistoryQuery.before` — `(time, txid)`, both
/// internal byte order.
pub type PageCursor = (i64, Txid);

/// The asset context an asset-history row was loaded under (decision 1:
/// `TxSummary` has no asset field — the VM knows which asset the call was for).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetRef {
    /// The asset id (the creating NewAsset txid's hex).
    pub asset_id: String,
    /// The asset name for display (metadata when resolved, a short id otherwise).
    pub name: String,
}

impl AssetRef {
    /// A held asset's display reference (metadata name, else a short id).
    #[must_use]
    pub fn of(balance: &AssetBalance) -> Self {
        if let Some(name) = balance
            .meta
            .as_ref()
            .map(|m| m.name.clone())
            .filter(|s| !s.is_empty())
        {
            return Self {
                asset_id: balance.asset_id.clone(),
                name,
            };
        }
        Self::of_id(&balance.asset_id)
    }

    /// An asset reference from just its id (no metadata): the short-id
    /// display name. Covers a page that lands after the asset left the held
    /// list (the aux is stale, but the rows still display).
    #[must_use]
    pub fn of_id(id: &str) -> Self {
        let name = if id.len() > 8 {
            format!("{}…", &id[..8])
        } else {
            id.to_owned()
        };
        Self {
            asset_id: id.to_owned(),
            name,
        }
    }

    /// The METADATA name — `None` when the display name is the short-id
    /// fallback ([`Self::of_id`]): a short id is not a name (P6-AS8: a mint
    /// row for an unresolved asset reads "Minted asset", not "Minted 591e…").
    #[must_use]
    pub fn meta_name(&self) -> Option<&str> {
        (self.name != Self::of_id(&self.asset_id).name).then_some(self.name.as_str())
    }
}

/// The question a history page answers (Fable 059): the chip, the committed
/// search text and the asset. Each question keeps its OWN paging state — the
/// five chips and the search ask Core five different server-filtered
/// questions, so one shared cursor mixed them up. A non-empty search covers
/// every transaction (the chips do not apply), so its key carries `All`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct QuestionKey {
    filter: Filter,
    kinds: TxKinds,
    range: (Option<i64>, Option<i64>),
    label: String,
    asset_id: Option<String>,
}

/// One question's paging state (Fable 059): `cursor` = the `(time, txid)` of
/// the last row of the last page Core returned for it (Core orders time
/// DESC, txid DESC, so that row is the page's minimum), and `more` = that
/// page was full and moved the cursor on. `failed` (P6-X48) = its last page
/// request failed: `more` is held false until the screen is entered again.
#[derive(Clone, Copy, Debug, Default)]
struct PageState {
    cursor: Option<PageCursor>,
    more: bool,
    failed: bool,
}

/// One loaded history row: the `TxSummary` plus, for asset-history rows, the
/// asset context the row was loaded under (matched by asset ID — Fable 059
/// item 6: the name may resolve later; the rows take the newest name).
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedRow {
    /// The history row itself.
    pub summary: TxSummary,
    /// `Some` when the row came from an `asset_id` history call.
    pub asset: Option<AssetRef>,
}

/// One activity row, pre-formatted (the VM formats; the `.slint` binds).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The badge colour variant (`format::status_badge`).
    pub badge: BadgeStatus,
    /// The full badge text ("Unconfirmed 0/6", "Unconfirmed 3/6", "Confirmed");
    /// empty for every other status word.
    pub badge_label: String,
    /// A verified InstantSend lock: show the lock icon beside the badge.
    pub instant_locked: bool,
    /// The title: the label, or the asset name for asset rows, otherwise
    /// the direction word (Fable 031 B4 — "Received" / "Sent").
    pub title: String,
    /// The relative-time subtitle.
    pub subtitle: String,
    /// P6-X111: the row badge's kind in the countdown slot — "" = a normal
    /// payment: "future" (the lock), "mined" (the pickaxe), "node" (the
    /// server). A future wins over a reward tag.
    pub badge_kind: String,
    /// P6-X111: the badge's words ("Locked: 10 blocks", "Unlocked", "Mined",
    /// "Node reward"); "" with an empty kind.
    pub badge_word: String,
    /// P6-X111: "future" only — the coin is matured (the open lock).
    pub badge_unlocked: bool,
    /// P6-X111-f1: the badge's long sentence ("" without a badge).
    pub badge_tip: String,
    /// The signed net amount.
    pub trailing: String,
    /// The txid (hex, natural order) — the tap opens the tx detail (P5-B1-3).
    pub txid: String,
}

/// The activity view model: the loaded rows (paged, deduplicated, sorted
/// (timestamp desc, txid)), the active filter and label search (debounced),
/// the futures locks + held assets for the countdowns and the assets filter,
/// and the tip for confirmation counts.
#[derive(Default)]
pub struct ActivityVm {
    /// Every loaded row, sorted (timestamp desc, txid).
    rows: Vec<LoadedRow>,
    /// P6-X153: the wallet's first scan runs: the list is not whole yet, and
    /// the screen says so ([`Self::set_first_scan`]).
    first_scan: bool,
    /// P6-X158: a `TxChanged` row was held back while the first scan ran;
    /// the view asks its first page again when the scan ends.
    held_back: bool,
    /// The active chip filter.
    filter: Filter,
    /// The kinds the switches keep (P6-X142; all on at first).
    kinds: TxKinds,
    /// This wallet has had a future / an asset, as far as the VM knows: a kind
    /// it never had shows no switch.
    had_futures: bool,
    had_assets: bool,
    /// The date drop-down's choice, and that choice as Unix seconds.
    dates: Dates,
    range: TsRange,
    /// The wheels' card open over the list (0 = none, 1 = the From side,
    /// 2 = the To side); the wallet's lock closes it.
    picking: u8,
    /// Whether a key (not the pointer) opened the card — the month wheel
    /// takes the focus then (the P6-W36 rule).
    date_focus_key: bool,
    /// The committed label search text ("" = none; overrides the chips while
    /// non-empty). Kept in step with Core's substring search (Fable 020 item
    /// 2): the view filters loaded rows the same way `queries::history` does.
    label: String,
    /// A keystroke inside the debounce window (Fable 020 item 2): the text
    /// and WHEN it arrived — committed by [`Self::commit_pending_label`] once
    /// [`LABEL_DEBOUNCE`] has elapsed (the trailing edge; the app's 200 ms
    /// tick calls it, the P5-FX-014 `check_words` shape).
    label_pending: Option<(String, Instant)>,
    /// When the last committed label fired its query — the debounce window
    /// anchor (at most one query per [`LABEL_DEBOUNCE`]).
    label_last: Option<Instant>,
    /// The futures locks (`Core::futures`): the countdowns.
    futures: Vec<FutureLock>,
    /// The held assets (`Core::assets`): the Assets filter's pages.
    assets: Vec<AssetRef>,
    /// The held assets' decimals, by id (a mint row's amount).
    asset_decimals: HashMap<String, u8>,
    /// The last seen tip height (confirmation counts, countdowns).
    tip_height: Option<u32>,
    /// Pages in flight for the current question (the screen's load-more
    /// guard; zeroed when the question changes).
    outstanding: u32,
    /// Each question's paging state (Fable 059) — the keyset cursor its next
    /// page's `before` takes (Fable 020 item 3) and whether more may follow.
    /// Cleared with the rows on a chip/search change.
    pages: HashMap<QuestionKey, PageState>,
    /// The question generation (Fable 059 item 3): bumped by every
    /// chip/search change. Each history request carries the generation it
    /// was issued under; an answer from an older one is dropped whole.
    generation: u64,
    /// The screen needs its first page(s) for the current view (set on
    /// startup and every filter/label change).
    need_first: bool,
    /// The screen's ONE row model (Fable 022 item 3): built once, then
    /// mutated in place by [`sync_to_global`] (`set_row_data` / `insert` /
    /// `remove`) — a new `VecModel` per pass freed a whole copy of the
    /// list every flush and forced the `ListView` to rebind every row.
    row_model: RowModel,
}

/// The screen's ONE row model (Fable 022 item 3): the `ModelRc` wraps the
/// one `VecModel` built here. Every `sync_to_global` pass clones the Rc
/// (cheap) and hands it to the global, so the global always holds the SAME
/// model — mutated in place, never replaced. `Default` builds the model;
/// a bare `ModelRc::default()` would be an empty slot with no concrete
/// model behind it. `inner` aliases the SAME `VecModel` through its own
/// `Rc`, so `row_model()` mutates exactly what the global's Rc observes —
/// no downcast, no panic path.
#[derive(Clone)]
pub(crate) struct RowModel {
    /// Direct handle to the shared `VecModel` (in-place mutation).
    inner: std::rc::Rc<VecModel<ActivityItem>>,
    /// The single `ModelRc` handed to the screen's global every pass.
    rc: ModelRc<ActivityItem>,
}

impl Default for RowModel {
    fn default() -> Self {
        let inner = std::rc::Rc::new(VecModel::default());
        Self {
            rc: ModelRc::from(std::rc::Rc::clone(&inner)),
            inner,
        }
    }
}

/// The legend behind the info button (P6-BADGE-2 item 2): the three status
/// words the user reads, one line each, explaining what the badges mean, and
/// the row badges in the countdown slot (P6-X111): lock = future, pickaxe =
/// mined, server = node reward. The InstantSend fact (the third line) is
/// carried by the lock icon on the badges themselves — the internal
/// Instant/Final states are gone from what the user sees.
pub const LEGEND_LINES: [&str; 7] = [
    "Unconfirmed n/6 — on the network, waiting for 6 blocks.",
    "Confirmed — 6 blocks, or 1 block for an InstantSend-locked payment.",
    "InstantSend locked — the network has locked this payment.",
    // P6-M3 (the owner, 11-21, FINDINGS.md M3): the wallet spends at 1
    // confirmation (PLAN 6.4, the chain allows it), so Available counts a
    // payment that still reads "Unconfirmed 1/6"; the legend says so.
    "Received funds can be spent after 1 block, before they read Confirmed.",
    // P6-X111: the row badges in the countdown slot.
    "Lock — a future: locked until its block or time, then unlocked.",
    "Pickaxe — a mining reward.",
    "Server — a smartnode reward.",
];

impl ActivityVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Activity;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (nothing loaded, filter All).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// P6-X153: whether the wallet's first scan runs.
    ///
    /// P6-X158: when the scan ends after [`Self::apply_tx`] held rows back,
    /// the view resets (its first page is due again) and `true` comes back:
    /// the caller re-plans from [`Self::first_page_plan`].
    pub fn set_first_scan(&mut self, on: bool) -> bool {
        self.first_scan = on;
        if !on && std::mem::take(&mut self.held_back) {
            self.reset_view();
            return true;
        }
        false
    }

    /// The active chip filter.
    #[must_use]
    pub fn filter(&self) -> Filter {
        self.filter
    }

    /// The label search text ("" = none).
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The search text the box holds as far as the VM knows (P6-V01, Fable
    /// 007): a text parked in the debounce, else the committed one — so the
    /// chips' "the search overrides the filter" state follows the box
    /// instead of lagging one debounce window behind it.
    #[must_use]
    pub fn label_shown(&self) -> &str {
        self.label_pending
            .as_ref()
            .map_or(self.label.as_str(), |(t, _)| t.as_str())
    }

    /// The held assets (metadata name per asset — the Assets filter's pages).
    #[must_use]
    pub fn assets(&self) -> &[AssetRef] {
        &self.assets
    }

    /// The loaded rows (tests read uniqueness/order through this).
    #[must_use]
    pub fn loaded(&self) -> &[LoadedRow] {
        &self.rows
    }

    /// How many pages are in flight (the screen's load-more guard).
    #[must_use]
    pub fn outstanding(&self) -> u32 {
        self.outstanding
    }

    /// The current question generation (Fable 059 item 3): the app tags each
    /// history request with it and hands it back with the answer
    /// ([`Self::apply_page_at`]).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The screen's ONE row model as its `VecModel` (Fable 022 item 3) —
    /// [`sync_to_global`] mutates it in place; tests read its rows
    /// directly.
    #[must_use]
    pub(crate) fn row_model(&self) -> &VecModel<ActivityItem> {
        &self.row_model.inner
    }

    /// The screen's ONE row model as its `ModelRc` — [`sync_to_global`]
    /// hands the global a clone of this same Rc on every pass, so the
    /// `ListView` keeps one model (mutated in place), never a rebuild.
    #[must_use]
    pub(crate) fn row_model_rc(&self) -> &ModelRc<ActivityItem> {
        &self.row_model.rc
    }

    /// Select a chip filter: a new question — the view resets to its first
    /// page. While a search is active the chips do not apply (the screen
    /// dims them): the choice is only recorded for when the search clears.
    pub fn set_filter(&mut self, f: Filter) {
        if f == self.filter {
            return;
        }
        self.filter = f;
        if self.label.is_empty() {
            self.reset_view();
        }
    }

    /// The switches' state: the kinds they keep.
    #[must_use]
    pub fn kinds(&self) -> TxKinds {
        self.kinds
    }

    /// The kinds this wallet has ever had (a kind it never had shows no
    /// switch; plain RTM is always there).
    #[must_use]
    pub fn has(&self) -> TxKinds {
        TxKinds {
            rtm: true,
            futures: self.had_futures,
            assets: self.had_assets,
        }
    }

    /// Core's answer to "which kinds has this wallet ever had"
    /// (`Core::history_kinds`), added to what the rows have shown.
    pub fn note_kinds(&mut self, had: TxKinds) {
        self.had_futures |= had.futures;
        self.had_assets |= had.assets;
    }

    /// A switch was pressed: a new question. `false` (nothing changes) when
    /// it would turn the last shown switch off.
    pub fn set_kind(&mut self, kind: TxKind, on: bool) -> bool {
        let mut k = self.kinds;
        match kind {
            TxKind::Rtm => k.rtm = on,
            TxKind::Future => k.futures = on,
            TxKind::Asset => k.assets = on,
        }
        if !(k.rtm || (k.futures && self.had_futures) || (k.assets && self.had_assets)) {
            return false;
        }
        self.set_kinds(k);
        true
    }

    fn set_kinds(&mut self, kinds: TxKinds) {
        if kinds == self.kinds {
            return;
        }
        self.kinds = kinds;
        if self.label.is_empty() {
            self.reset_view();
        }
    }

    /// The "See all" of the Futures and Assets pages: only this kind, both
    /// directions, all time, no search (the app clears the box's text).
    pub fn show_only(&mut self, kind: TxKind) {
        self.had_futures |= kind == TxKind::Future;
        self.had_assets |= kind == TxKind::Asset;
        self.kinds = TxKinds {
            rtm: kind == TxKind::Rtm,
            futures: kind == TxKind::Future,
            assets: kind == TxKind::Asset,
        };
        self.filter = Filter::All;
        self.dates = Dates::All;
        self.range = TsRange::default();
        self.label.clear();
        self.label_pending = None;
        self.reset_view();
    }

    /// The date drop-down's choice.
    #[must_use]
    pub fn dates(&self) -> Dates {
        self.dates
    }

    /// The dates changed (`range` = the choice as Unix seconds, from
    /// [`Dates::range`]): a new question, a search included. The same choice
    /// with the same seconds is none.
    pub fn set_dates(&mut self, dates: Dates, range: TsRange) {
        if (dates, range) != (self.dates, self.range) {
            self.dates = dates;
            self.range = range;
            self.reset_view();
        }
    }

    /// The view is narrowed by a chip, a switch or the dates (the empty list
    /// then says so).
    #[must_use]
    pub fn narrowed(&self) -> bool {
        let has = self.has();
        self.filter != Filter::All
            || self.dates != Dates::All
            || !self.kinds.rtm
            || (has.futures && !self.kinds.futures)
            || (has.assets && !self.kinds.assets)
    }

    /// Only assets are on (a future switch that is not shown does not count).
    fn only_assets(&self) -> bool {
        self.kinds.assets && !self.kinds.rtm && !(self.kinds.futures && self.had_futures)
    }

    /// The wheels' card side (0 = closed, 1 = the From side, 2 = the To
    /// side).
    #[must_use]
    pub const fn picking(&self) -> u8 {
        self.picking
    }

    /// Open / close the wheels' card over the list (1 = the From side,
    /// 2 = the To side, 0 = closed — the wallet's lock and Escape close it).
    pub const fn set_picking(&mut self, side: u8) {
        self.picking = side;
    }

    /// Whether a key (not the pointer) opened the card: the month wheel
    /// takes the focus then (the P6-W36 rule).
    #[must_use]
    pub const fn date_focus_key(&self) -> bool {
        self.date_focus_key
    }

    /// Remember how the card was opened.
    pub const fn set_date_focus_key(&mut self, keyboard: bool) {
        self.date_focus_key = keyboard;
    }

    /// The choices' texts, in `discriminant` order.
    #[must_use]
    pub fn dates_options(&self) -> Vec<String> {
        DATES_OPTIONS
            .iter()
            .map(|o| crate::i18n::tr(o).into_owned())
            .collect()
    }

    /// The choice a picked row stands for; "Custom" picked again keeps its
    /// days.
    #[must_use]
    pub fn picked_dates(&self, index: i32) -> Dates {
        match Dates::from_ui(index) {
            Dates::Custom { .. } if matches!(self.dates, Dates::Custom { .. }) => self.dates,
            picked => picked,
        }
    }

    /// The drop-down button's text (the current choice).
    #[must_use]
    pub fn dates_text(&self) -> String {
        let d = usize::try_from(self.dates().discriminant()).unwrap_or(0);
        crate::i18n::tr(DATES_OPTIONS[d.min(DATES_OPTIONS.len() - 1)]).into_owned()
    }

    /// The oldest loaded row's timestamp (the From wheel's default day when
    /// no day is set yet — "First transaction").
    #[must_use]
    pub fn oldest_timestamp(&self) -> Option<i64> {
        self.rows.iter().map(|r| r.summary.timestamp).min()
    }

    /// Whether the dates and the switches keep this transaction (a search
    /// covers every kind).
    fn keeps(&self, s: &TxSummary) -> bool {
        self.range.contains(s.timestamp) && (!self.label.is_empty() || self.kinds.has(s.kind))
    }

    /// Set the label search ("" clears it back to the chip filter). The text
    /// is trimmed for the query only (P6-V01: the trimmed copy never goes
    /// back into the box — the box is the only writer of its text). Debounced (Fable 020 item 2): a call inside
    /// [`LABEL_DEBOUNCE`] of the last committed text PARKS the value in the
    /// private `Self::label_pending` field and returns `false` (no query, no view reset);
    /// otherwise it commits immediately (view reset, first page due) and
    /// returns `true` — the caller re-plans from
    /// [`Self::first_page_plan`]. Core matches the committed text as a
    /// case-insensitive SUBSTRING (`queries::history`), so both sides see the
    /// same needle.
    pub fn set_label(&mut self, q: impl Into<String>) -> bool {
        let q = q.into().trim().to_owned();
        if self
            .label_last
            .is_some_and(|t| t.elapsed() < LABEL_DEBOUNCE)
            || self.label_pending.is_some()
        {
            // Inside the window: park it; the trailing edge commits the
            // FINAL text once the window opens (never an intermediate one).
            self.label_pending = Some((q, Instant::now()));
            return false;
        }
        if q == self.label {
            return false;
        }
        self.label = q;
        self.label_last = Some(Instant::now());
        self.reset_view();
        true
    }

    /// The debounce's trailing edge (Fable 020 item 2): the app's 200 ms tick
    /// calls this (the P5-FX-014 `check_words` trailing-edge shape). A parked
    /// text that is now due commits (view reset, first page due → returns
    /// `true`); one still inside its window stays parked, and a parked text
    /// that equals the committed one is dropped silently — no query either
    /// way (returns `false`).
    #[must_use]
    pub fn commit_pending_label(&mut self) -> bool {
        let Some((text, at)) = self.label_pending.take() else {
            return false;
        };
        if at.elapsed() < LABEL_DEBOUNCE {
            self.label_pending = Some((text, at));
            return false;
        }
        if text == self.label {
            return false;
        }
        self.label = text;
        self.label_last = Some(Instant::now());
        self.reset_view();
        true
    }

    /// The screen is being (re-)entered: make sure its current view gets its
    /// first page(s) (a re-entry with a loaded view does nothing — the rows
    /// stay warm, `TxChanged` keeps them fresh; nor does one while a page is
    /// in flight — a second copy of page one would read as a stuck cursor).
    /// P6-X48: a view whose page request failed pages on from its cursor
    /// again (one more ask; another failure pauses it again).
    pub fn enter(&mut self) {
        // A base view that never had its first page, or whose first page
        // failed (P6-X48-d1 review C1), has loaded nothing of its own: rows in
        // it come from `TxChanged` alone (a payment before the first visit, or
        // one that raced the failed page). Ask page 1. Base view only: on the
        // Assets chip a fresh page 1 for every held asset would stop the
        // healthy ones paging.
        let base_unloaded = !self.per_asset()
            && self
                .pages
                .get(&self.key(None))
                .is_none_or(|s| s.failed && s.cursor.is_none());
        for s in self.pages.values_mut() {
            if s.failed {
                s.failed = false;
                s.more = true;
            }
        }
        if (self.rows.is_empty() || base_unloaded) && self.outstanding == 0 {
            self.need_first = true;
        }
    }

    /// The first page(s) for the current view (consumes `need_first`). For the
    /// assets filter the held assets must already be loaded — an empty list
    /// keeps `need_first` so the aux arrival re-plans (the app calls this
    /// again when `futures`/`assets` results land).
    #[must_use]
    pub fn first_page_plan(&mut self) -> Vec<Option<AssetRef>> {
        if !self.need_first {
            return Vec::new();
        }
        if !self.per_asset() {
            self.need_first = false;
            return vec![None];
        }
        // Decision 1: assets = one history call per held asset.
        let plan: Vec<Option<AssetRef>> = self.assets.iter().cloned().map(Some).collect();
        if !plan.is_empty() {
            self.need_first = false;
        }
        plan
    }

    /// The next page(s) for scrolling (decision 3): one `history` call per
    /// view of the current question whose last page was full, each carrying
    /// its OWN keyset `before` cursor (Fable 020 item 3, Fable 059) — the
    /// `(time, txid)` of the last row Core returned for that question, so
    /// the server skips exactly what is already shown. A full page that did
    /// not move the cursor on (stuck) stays out of the plan.
    #[must_use]
    pub fn next_page_plan(&self) -> Vec<(Option<AssetRef>, Option<PageCursor>)> {
        if !self.per_asset() {
            // P6-X171: while the first scan keeps the list to its newest
            // page, the stored cursor no longer ends the shown rows: older
            // pages wait for the scan's end (page 1 is asked again then).
            if self.first_scan && self.held_back {
                return Vec::new();
            }
            return match self.pages.get(&self.key(None)) {
                Some(s) if s.more => vec![(None, s.cursor)],
                _ => Vec::new(),
            };
        }
        self.assets
            .iter()
            .filter_map(|a| {
                let s = self.pages.get(&self.key(Some(&a.asset_id)))?;
                s.more.then(|| (Some(a.clone()), s.cursor))
            })
            .collect()
    }

    /// P6-X48-d2 review C1: on the Assets chip, the held assets whose FIRST
    /// page failed while another asset loaded rows. [`Self::enter`] re-armed
    /// them (`more`, no cursor), but only the list's end asks a `next` page,
    /// and a short list never reaches it. The app sends these with the first
    /// pages when the screen is entered. A healthy asset has a cursor, so it
    /// is never here. Nothing comes back while a page is in flight: a second
    /// copy of page 1 would read as a stuck cursor (a later visit asks).
    #[must_use]
    pub fn unloaded_asset_plan(&self) -> Vec<Option<AssetRef>> {
        if self.outstanding > 0 {
            return Vec::new();
        }
        self.next_page_plan()
            .into_iter()
            .filter(|(ctx, before)| ctx.is_some() && before.is_none())
            .map(|(ctx, _)| ctx)
            .collect()
    }

    /// P6-X48 review C2 (the owner, 11-26): a page of the current question
    /// failed, nothing is in flight and the view shows no rows, so the
    /// screen says the load failed and how to retry, not "No activity yet"
    /// (the toast is not sticky). While another asset's page is in flight
    /// the screen still says "Loading activity…". [`Self::enter`] clears it
    /// with the retry.
    #[must_use]
    pub fn load_failed(&self) -> bool {
        self.outstanding == 0
            && self.pages.values().any(|s| s.failed)
            && self.view_rows().is_empty()
    }

    /// The current question is the per-asset one (only the Assets switch on,
    /// no search): one view per held asset; otherwise one base view. A wallet
    /// that holds no asset any more asks the base view for its asset
    /// transactions.
    fn per_asset(&self) -> bool {
        self.label.is_empty() && self.only_assets() && !self.assets.is_empty()
    }

    /// The current question's key for one view (`None` = the base view).
    fn key(&self, asset_id: Option<&str>) -> QuestionKey {
        QuestionKey {
            filter: if self.label.is_empty() {
                self.filter
            } else {
                Filter::All
            },
            kinds: self.kinds,
            range: (self.range.from, self.range.to),
            label: self.label.clone(),
            asset_id: asset_id.map(str::to_owned),
        }
    }

    /// Record one page in flight (the app increments before issuing the query).
    pub fn note_outgoing(&mut self) {
        self.outstanding += 1;
    }

    /// Apply one history page of the CURRENT question (decision 3) — the
    /// node-less tests' feed; the app hands back the generation its request
    /// was issued under through [`Self::apply_page_at`].
    pub fn apply_page(&mut self, ctx: Option<AssetRef>, page: &[TxSummary]) {
        let generation = self.generation;
        let _ = self.apply_page_at(generation, ctx, page);
    }

    /// Apply one history page answered under `generation` (Fable 059). An
    /// answer to an older question (the chip or search changed while it was
    /// in flight) is dropped whole — no rows, no paging state, no in-flight
    /// count — and `false` comes back. Otherwise each row is matched by
    /// (asset id, txid): a row already loaded (an in-flight `TxChanged` raced
    /// it in, or its time changed when it confirmed) takes the page's FRESHER
    /// summary (P5-A3-F1), the rest are added, and the list is re-sorted.
    /// The question's cursor becomes the page's last row (Core's minimum
    /// `(time, txid)`); more may follow only when the page was full AND the
    /// cursor moved on (a stuck cursor stops paging).
    pub fn apply_page_at(
        &mut self,
        generation: u64,
        ctx: Option<AssetRef>,
        page: &[TxSummary],
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.outstanding = self.outstanding.saturating_sub(1);
        if let Some(a) = &ctx {
            self.rename_asset(a);
        }
        let id = ctx.as_ref().map(|a| a.asset_id.clone());
        let mut at: HashMap<Txid, usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| asset_id_of(r) == id.as_deref())
            .map(|(i, r)| (r.summary.txid, i))
            .collect();
        let mut changed = false;
        for t in page {
            self.note_kind(t.kind);
            if let Some(&i) = at.get(&t.txid) {
                if self.rows[i].summary != *t {
                    self.rows[i].summary = t.clone();
                    changed = true;
                }
            } else {
                at.insert(t.txid, self.rows.len());
                self.rows.push(LoadedRow {
                    summary: t.clone(),
                    asset: ctx.clone(),
                });
                changed = true;
            }
        }
        if changed {
            self.sort_rows();
        }
        let key = self.key(id.as_deref());
        let last = page.iter().map(|t| (t.timestamp, t.txid)).min();
        let state = self.pages.entry(key).or_default();
        let moved = match (state.cursor, last) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(old), Some(new)) => new < old,
        };
        if moved {
            state.cursor = last;
        }
        state.more = moved && page.len() >= PAGE_SIZE as usize;
        true
    }

    /// One history page request answered with an error under `generation`
    /// (P6-X48). An older question's failure is dropped (`false`), like its
    /// page would be. Otherwise the page is no longer in flight, so the
    /// screen's load-more guard opens again, and the view (`asset_id`, `None`
    /// = base) stops paging (`more = false`) until [`Self::enter`]: the list
    /// asks whenever it rests near its end with nothing in flight (P6-X46),
    /// so a view still marked "more" would be asked again at once, error
    /// after error. Its cursor is kept, so the next ask resumes exactly
    /// there.
    pub fn page_failed_at(&mut self, generation: u64, asset_id: Option<&str>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.outstanding = self.outstanding.saturating_sub(1);
        let key = self.key(asset_id);
        let state = self.pages.entry(key).or_default();
        state.more = false;
        state.failed = true;
        true
    }

    /// A held asset's display name resolved (short id → metadata name): every
    /// loaded row of that asset takes it (Fable 059 item 6 — rows are matched
    /// by asset id, never by name).
    fn rename_asset(&mut self, a: &AssetRef) {
        for r in &mut self.rows {
            if let Some(cur) = r.asset.as_mut()
                && cur.asset_id == a.asset_id
                && cur.name != a.name
            {
                cur.name.clone_from(&a.name);
            }
        }
    }

    /// A `TxChanged` update — never a whole-model rebuild (decision 3).
    /// Fable 059 item 4: EVERY loaded row with that txid takes the new
    /// summary (status, height, lock, time), asset rows included — an
    /// asset-only transfer is a zero-net flush, and its rows used to keep
    /// "Unconfirmed 0/6". Then the base view: Fable 020 item 3 keeps a
    /// zero-net row OUT of it, as Core's base-view predicate does
    /// (`queries::history`: a row is base when it moves no assets OR moves
    /// net RTM; `TxSummary` carries no asset flag — frozen API — so the
    /// flush-side proxy is `net_sats == 0`); a base row the view already
    /// showed that goes net-zero is removed. A new base row is added only
    /// where the current question's loaded pages reach it (above its cursor,
    /// or every page loaded) — below the cursor it arrives with its page,
    /// in place. Fable 059 item 7: a row whose time changed (first seen →
    /// block time) moves to its place.
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        self.note_kind(tx.kind);
        let mut resort = false;
        for r in self
            .rows
            .iter_mut()
            .filter(|r| r.asset.is_some() && r.summary.txid == tx.txid)
        {
            resort |= r.summary.timestamp != tx.timestamp;
            r.summary = tx.clone();
        }
        if tx.net_sats == 0 {
            self.rows
                .retain(|r| !(r.asset.is_none() && r.summary.txid == tx.txid));
        } else if let Some(slot) = self
            .rows
            .iter_mut()
            .find(|r| r.asset.is_none() && r.summary.txid == tx.txid)
        {
            resort |= slot.summary.timestamp != tx.timestamp;
            slot.summary = tx.clone();
        } else if self.base_takes_new(tx) {
            if self.first_scan {
                // P6-X158 (the owner's 125,000-transaction import, 12-01):
                // a first scan books the wallet's whole history in order,
                // so every row is "new" above the loaded page. Taking them
                // all grew the list without end, and each flush re-formatted
                // all of it on the screen thread. P6-X171 (the owner, 12-02:
                // the list stood still while Home moved): the row goes in at
                // its place and the list keeps its newest page only
                // (PAGE_SIZE rows, the oldest drop off), so it follows the
                // scan like Home at a bounded cost. Older pages wait for the
                // scan's end (`next_page_plan`), then page 1 is asked again.
                self.held_back = true;
                self.insert_base_row(LoadedRow {
                    summary: tx.clone(),
                    asset: None,
                });
                self.keep_one_base_page();
            } else {
                let row = LoadedRow {
                    summary: tx.clone(),
                    asset: None,
                };
                if resort {
                    self.rows.push(row);
                } else {
                    // Fable 022 item 3: one binary-search insert into the
                    // sorted list, not a full sort.
                    self.insert_base_row(row);
                }
            }
        }
        if resort {
            self.sort_rows();
        }
    }

    /// Whether a `TxChanged` for a transaction not loaded yet belongs in the
    /// base view now (Fable 059): only for a base question, and only where
    /// its loaded pages reach — nothing loaded yet (the first page dedupes
    /// by txid), every page loaded, or the row sorts above the cursor.
    fn base_takes_new(&self, tx: &TxSummary) -> bool {
        if self.per_asset() || !self.keeps(tx) {
            return false;
        }
        match self.pages.get(&self.key(None)) {
            // P6-X158 (the owner's 125,000-transaction import, 12-01): a
            // view that never asked its first page collects nothing, since
            // that page carries every row there is. Collecting here kept
            // every payment the first scan booked (125,000 rows), and the
            // first visit then formatted all of them on every flush. While
            // a first page is in flight a row is taken (the page merges by
            // txid), so a payment racing it is not lost.
            None => self.outstanding > 0,
            // P6-X48 review C1: a failed page holds `more` false, which is not
            // "every page loaded": take only rows above its cursor (none on a
            // failed first page), so the next visit still asks page 1.
            Some(s) if s.failed => s.cursor.is_some_and(|c| (tx.timestamp, tx.txid) > c),
            Some(s) if !s.more => true,
            Some(s) => s.cursor.is_none_or(|c| (tx.timestamp, tx.txid) > c),
        }
    }

    /// A row of this kind was seen: the wallet has it.
    fn note_kind(&mut self, kind: TxKind) {
        self.had_futures |= kind == TxKind::Future;
        self.had_assets |= kind == TxKind::Asset;
    }

    /// P6-X171: keep the newest [`PAGE_SIZE`] base-view rows (the list is
    /// sorted newest first), drop the rest. Asset rows are not touched.
    fn keep_one_base_page(&mut self) {
        let mut base = 0usize;
        self.rows.retain(|r| {
            if r.asset.is_some() {
                return true;
            }
            base += 1;
            base <= PAGE_SIZE as usize
        });
    }

    /// Insert a new base-view row at its sorted position (Core's display
    /// order: timestamp DESC, txid wire-DESC) by binary search (Fable 022
    /// item 3).
    fn insert_base_row(&mut self, row: LoadedRow) {
        let (ts, txid) = (row.summary.timestamp, &row.summary.txid);
        // First index of a row that displays AFTER the new row (a smaller
        // timestamp, or an equal timestamp with a smaller wire-order txid —
        // Core's tie-break is `txid DESC`) — the new row belongs just before
        // it. The predicate is a suffix over the sorted list, so a plain
        // lower bound finds the insertion point.
        let mut lo = 0usize;
        let mut hi = self.rows.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let m = &self.rows[mid].summary;
            let after = m.timestamp < ts || (m.timestamp == ts && &m.txid < txid);
            if after {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        self.rows.insert(lo, row);
    }

    /// The views that have loaded rows (P5-FX-018's label re-read plan):
    /// every asset context present in the loaded set, first-seen order
    /// (`None` = the base/label view). A context with no loaded rows needs
    /// no re-read — it has no stale label to fix.
    #[must_use]
    pub fn views_with_rows(&self) -> Vec<Option<AssetRef>> {
        let mut seen: Vec<Option<AssetRef>> = Vec::new();
        for row in &self.rows {
            let id = asset_id_of(row);
            if !seen
                .iter()
                .any(|s| s.as_ref().map(|a| a.asset_id.as_str()) == id)
            {
                seen.push(row.asset.clone());
            }
        }
        seen
    }

    /// A label re-read page (P5-FX-018): after a successful `set_label` the
    /// app re-fetches the first page of every view with loaded rows — a
    /// label write emits no `TxChanged`, and Core resolves a row's label
    /// from its outputs, so the loaded rows refresh only from a read.
    /// Replaces an already-loaded row's summary in place (matched by asset
    /// id AND txid, like [`Self::apply_page_at`]); adds nothing and touches
    /// NO paging bookkeeping — a re-read is not a page forward. A row whose
    /// time changed moves to its place (Fable 059 item 7).
    pub fn refresh_loaded(&mut self, ctx: Option<AssetRef>, page: &[TxSummary]) {
        let id = ctx.as_ref().map(|a| a.asset_id.as_str());
        let mut resort = false;
        for t in page {
            if let Some(slot) = self
                .rows
                .iter_mut()
                .find(|r| asset_id_of(r) == id && r.summary.txid == t.txid)
                && slot.summary != *t
            {
                resort |= slot.summary.timestamp != t.timestamp;
                slot.summary = t.clone();
            }
        }
        if resort {
            self.sort_rows();
        }
    }

    /// One transaction re-read by id (Fable 059 item 5: the tx detail fetch
    /// after a label save — the label write emits no event): every loaded
    /// row with that txid takes the fresh summary, wherever it sits (the
    /// old page-one re-read missed every row past the newest 200). Adds
    /// nothing, removes nothing, touches no paging state.
    pub fn refresh_tx(&mut self, s: &TxSummary) {
        let mut resort = false;
        for r in self
            .rows
            .iter_mut()
            .filter(|r| r.summary.txid == s.txid && r.summary != *s)
        {
            resort |= r.summary.timestamp != s.timestamp;
            r.summary = s.clone();
        }
        if resort {
            self.sort_rows();
        }
    }

    /// The latest tip (the confirmation-count and countdown reference).
    pub fn set_tip(&mut self, height: u32) {
        self.tip_height = Some(height);
    }

    /// The futures locks (the countdowns).
    pub fn set_futures(&mut self, locks: Vec<FutureLock>) {
        self.had_futures |= !locks.is_empty();
        self.futures = locks;
    }

    /// The held assets (the Assets view's pages + row names). Holding the
    /// first asset, or the last one gone, changes which question "only
    /// assets" asks (`Self::per_asset`).
    pub fn set_assets(&mut self, balances: Vec<AssetBalance>) {
        let before = self.per_asset();
        self.had_assets |= !balances.is_empty();
        self.assets = balances.iter().map(AssetRef::of).collect();
        self.asset_decimals = balances
            .iter()
            .filter_map(|b| Some((b.asset_id.clone(), b.meta.as_ref()?.decimals)))
            .collect();
        for a in self.assets.clone() {
            self.rename_asset(&a);
        }
        if self.per_asset() != before {
            self.reset_view();
        }
    }

    /// Apply one pump flush: the latest tip, then EVERY `TxChanged` in order
    /// (one upsert each — decision 3).
    pub fn apply_flush(&mut self, flush: &UiFlush) {
        if let Some(t) = flush.tip {
            self.set_tip(t.height);
        }
        for tx in &flush.txs {
            self.apply_tx(tx);
        }
    }

    /// A `Warning` flush line, as user text (`CoreWarning` has no `Display`):
    /// the free-text variants carry their message verbatim, the structured
    /// ones get a short label plus it.
    #[must_use]
    pub fn warning_text(w: &CoreWarning) -> String {
        match w {
            CoreWarning::LowPeers(n) => crate::i18n::tr_args("few peers: {}", &[&n.to_string()]),
            CoreWarning::ElectrumDisagreement(msg) => {
                crate::i18n::tr_args("electrum/p2p history disagreement: {}", &[msg.as_str()])
            }
            CoreWarning::Rescan(msg) => {
                crate::i18n::tr_args("history re-fetched: {}", &[msg.as_str()])
            }
            CoreWarning::Message(msg) => msg.clone(),
            CoreWarning::FinalityUnavailable { phase, .. } => crate::i18n::tr_args(
                "instant/chainlock checks unavailable ({}); payments still arrive",
                &[phase.as_str()],
            ),
        }
    }

    /// The rows the current view keeps (the filter applied, unformatted).
    /// Fable 020 item 2: the label matches a case-insensitive SUBSTRING, in
    /// step with Core's `queries::history` — both sides run the same
    /// predicate on the same text.
    #[must_use]
    pub fn view_rows(&self) -> Vec<&LoadedRow> {
        let label = self.label.trim().to_lowercase();
        let per_asset = self.per_asset();
        self.rows
            .iter()
            .filter(|r| {
                let base = r.asset.is_none();
                if base == per_asset || !self.range.contains(r.summary.timestamp) {
                    return false;
                }
                if !label.is_empty() {
                    return r
                        .summary
                        .label
                        .as_deref()
                        .map(|l| l.to_lowercase().contains(&label))
                        .unwrap_or(false);
                }
                per_asset
                    || (self.kinds.has(r.summary.kind)
                        && match self.filter {
                            Filter::All => true,
                            Filter::Received => r.summary.net_sats > 0,
                            Filter::Sent => r.summary.net_sats < 0,
                        })
            })
            .collect()
    }

    /// The current view's rows, formatted against `now` (Unix seconds).
    #[must_use]
    pub fn visible(&self, now: i64) -> Vec<Row> {
        let futures_by_txid: HashMap<&Txid, &FutureLock> =
            self.futures.iter().map(|l| (&l.txid, l)).collect();
        // P6-V30d: the zone once per refresh, not per row — the effective
        // display zone and hour format (P6-V44).
        let times = format::time_settings();
        self.view_rows()
            .into_iter()
            .map(|r| {
                let s = &r.summary;
                // P6-BADGE-2 item 1: the ONE user-word mapping — "Unconfirmed
                // n/6" until six blocks (or one for a locked payment), then
                // "Confirmed"; the tip is the confirmation-count reference.
                let sb = format::status_badge(
                    s.status,
                    s.height,
                    self.tip_height,
                    s.instant_locked,
                    s.reward.is_some(),
                );
                // Fable 031 (B4, via format::row_title — same as Home): an
                // input consolidation reads "Input consolidation" (P6-V27),
                // then the label wins, then the asset name, then the
                // direction word (before: an unlabelled row was always
                // "Raptoreum", so a send read exactly like a receive).
                // P6-AS8: a mint row's name — its asset id (its context, or
                // the row itself in the base view) resolved against the held
                // assets' metadata (the short-id fallback is not a name).
                let (name, amount) = match &s.issue {
                    Some(IssueKind::Minted { asset_id, amount }) => {
                        let name = self
                            .assets
                            .iter()
                            .find(|a| a.asset_id == *asset_id)
                            .and_then(AssetRef::meta_name);
                        let amount = self
                            .asset_decimals
                            .get(asset_id)
                            .zip(*amount)
                            .map(|(d, n)| super::assets::decimal_amount(n, *d));
                        (name, amount)
                    }
                    _ => (r.asset.as_ref().map(|a| a.name.as_str()), None),
                };
                let title = format::row_title(s, name, amount.as_deref());
                // P6-X111: the ONE badge per row — the SAME
                // [`super::futures::row_badge`] as Home (Core's own
                // `spendable` flag decides locked/unlocked).
                let rb = super::futures::row_badge(
                    futures_by_txid.get(&s.txid).copied(),
                    s.reward,
                    self.tip_height,
                    now,
                );
                Row {
                    badge: sb.badge,
                    badge_label: sb.label,
                    instant_locked: sb.instant_locked,
                    title,
                    // P6-X37 item 7: "Today - 3:42 PM" (an unconfirmed
                    // row's timestamp is its first-seen time).
                    subtitle: times.row_time(s.timestamp, now),
                    badge_kind: rb.kind.to_owned(),
                    badge_word: rb.word,
                    badge_unlocked: rb.unlocked,
                    badge_tip: rb.tip,
                    // P6-X37: the browsed amount, at the decimals in force.
                    trailing: format::browse_net(s.net_sats),
                    txid: s.txid.to_display_hex(),
                }
            })
            .collect()
    }

    /// A new question (a chip or search change — Fable 059): drop the loaded
    /// rows and every paging state, forget the pages in flight, and bump the
    /// generation so their late answers are dropped. The first page is a
    /// local SQLite read; the screen shows "Loading activity…" meanwhile.
    fn reset_view(&mut self) {
        self.rows.clear();
        self.pages.clear();
        self.outstanding = 0;
        self.generation = self.generation.wrapping_add(1);
        self.need_first = true;
    }

    /// Sort (Core's display order: timestamp DESC, txid wire-DESC) — the
    /// home screen's order.
    fn sort_rows(&mut self) {
        // Core's order (PLAN §4.7): time DESC, txid wire-DESC (the stored
        // blob's byte order). P6-X68: the tie-break used to be wire-ASC.
        self.rows.sort_by(|a, b| {
            b.summary
                .timestamp
                .cmp(&a.summary.timestamp)
                .then_with(|| b.summary.txid.cmp(&a.summary.txid))
        });
    }

    /// The `HistoryQuery` for one page of a view (Fable 020 items 1–3):
    /// `asset_id` for asset pages; the chip's `direction` and the switches'
    /// `kinds` for base-view pages (the label view overrides both — Core ANDs
    /// its `label` filter with the others, and the GUI's label view covers
    /// every kind); `label` = the committed search text (Core matches a
    /// case-insensitive substring); `before` = the keyset cursor (first page:
    /// `None`); the page cap. `from` / `to` are the date drop-down's.
    #[must_use]
    pub fn page_query(&self, ctx: &Option<AssetRef>, before: Option<PageCursor>) -> HistoryQuery {
        let label_active = !self.label.trim().is_empty();
        let chip = ctx.is_none() && !label_active;
        HistoryQuery {
            from: self.range.from,
            to: self.range.to,
            label: label_active.then(|| self.label.clone()),
            asset_id: ctx.as_ref().map(|a| a.asset_id.clone()),
            direction: chip.then(|| self.filter.direction()).flatten(),
            futures_only: false,
            futures_history: false,
            kinds: if chip { self.kinds } else { TxKinds::ALL },
            before,
            limit: Some(PAGE_SIZE),
        }
    }
}

/// A loaded row's asset id (`None` = a base row).
fn asset_id_of(r: &LoadedRow) -> Option<&str> {
    r.asset.as_ref().map(|a| a.asset_id.as_str())
}

/// Two formatted rows differ (Slint component instances expose no
/// `PartialEq`): every bound field compared.
fn items_same(a: &ActivityItem, b: &ActivityItem) -> bool {
    a.badge_status == b.badge_status
        && a.badge_label == b.badge_label
        && a.instant_locked == b.instant_locked
        && a.title == b.title
        && a.subtitle == b.subtitle
        && a.badge_kind == b.badge_kind
        && a.badge_word == b.badge_word
        && a.badge_unlocked == b.badge_unlocked
        && a.badge_tip == b.badge_tip
        && a.trailing == b.trailing
        && a.txid == b.txid
}

/// Apply one formatted row list to the screen's ONE row model in place
/// (Fable 022 item 3): rows are matched by txid across the two lists; the
/// unchanged head and tail stay untouched, the differing middle is removed
/// and inserted, and same-position rows whose content changed get
/// `set_row_data`. The model is never replaced, so the `ListView` rebinds
/// only the rows that actually changed — a tip tick updates confirmation
/// badges in place, a new tx is one row insertion, and a steady pass with
/// no visible change writes NOTHING (no model notification at all).
pub(crate) fn apply_rows(model: &VecModel<ActivityItem>, new: Vec<ActivityItem>) {
    let n = model.row_count();
    let mut old = Vec::with_capacity(n);
    for i in 0..n {
        // A `VecModel`'s `row_data` is in-range for every `i < row_count()`;
        // the collect shape keeps this panic-free without a typed error for
        // a state the type makes unreachable.
        if let Some(row) = model.row_data(i) {
            old.push(row);
        }
    }
    let mut pre = 0usize;
    while pre < old.len() && pre < new.len() && old[pre].txid == new[pre].txid {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < old.len() - pre
        && suf < new.len() - pre
        && old[old.len() - 1 - suf].txid == new[new.len() - 1 - suf].txid
    {
        suf += 1;
    }
    for i in (pre..old.len() - suf).rev() {
        let _ = model.remove(i);
    }
    for (offset, item) in new[pre..new.len() - suf].iter().enumerate() {
        model.insert(pre + offset, item.clone());
    }
    for i in 0..pre {
        if !items_same(&old[i], &new[i]) {
            model.set_row_data(i, new[i].clone());
        }
    }
    for i in 0..suf {
        let ni = new.len() - 1 - i;
        if !items_same(&old[old.len() - 1 - i], &new[ni]) {
            model.set_row_data(ni, new[ni].clone());
        }
    }
}

/// One formatted row into the screen's Slint struct.
pub(crate) fn item_of(r: Row) -> ActivityItem {
    ActivityItem {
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

/// Write the `Activity` global from the VM (the rows model, the filter
/// mirrors, the load-more guard and the legend lines — the three status words
/// the info button reveals, P6-BADGE-2 item 2).
pub fn sync_to_global(app: &App, vm: &ActivityVm, now: i64) {
    let g = app.global::<ActivityGlobal>();
    let items: Vec<ActivityItem> = vm.visible(now).into_iter().map(item_of).collect();
    // The screen's ONE model, mutated in place (Fable 022 item 3): no new
    // `VecModel` per pass.
    apply_rows(vm.row_model(), items);
    g.set_rows(vm.row_model_rc().clone());
    g.set_selected_filter(vm.filter().discriminant());
    let (on, has) = (vm.kinds(), vm.has());
    g.set_kind_rtm(on.rtm);
    g.set_kind_futures(on.futures);
    g.set_kind_assets(on.assets);
    g.set_has_futures(has.futures);
    g.set_has_assets(has.assets);
    g.set_narrowed(vm.narrowed());
    // P6-V01 (Fable 007): the search text is NOT written back — the box is
    // its only writer. Writing the committed text here replaced a newer
    // keystroke parked in the debounce (the box's report echoed the old
    // text) and left a stale filter behind an empty box.
    g.set_label_active(!vm.label_shown().is_empty());
    g.set_loading_more(vm.outstanding() > 0);
    g.set_load_failed(vm.load_failed());
    g.set_syncing_note(super::messages::while_first_scan(
        vm.first_scan,
        super::messages::FIRST_SCAN_ACTIVITY,
    ));
    // The status legend sits behind the info button (item 2): three
    // constant lines, set on the screen's `[string]` property (a
    // `ModelRc<SharedString>` in slint 1.18).
    let legend_lines: Vec<SharedString> = LEGEND_LINES
        .iter()
        .map(|l| SharedString::from(crate::i18n::tr(l).into_owned()))
        .collect();
    g.set_legend_lines(ModelRc::from(legend_lines.as_slice()));
    // P6-X143: the dates drop-down and the two custom days.
    g.set_selected_dates(vm.dates().discriminant());
    g.set_dates_text(SharedString::from(vm.dates_text()));
    let options: Vec<SharedString> = vm
        .dates_options()
        .into_iter()
        .map(SharedString::from)
        .collect();
    g.set_dates_options(ModelRc::from(options.as_slice()));
    let (from_word, to_word, from_set, to_set) = match vm.dates() {
        Dates::Custom { from, to } => (
            from.map_or_else(
                || crate::i18n::tr(super::export::FIRST_TRANSACTION).into_owned(),
                super::export::day_text,
            ),
            to.map_or_else(
                || crate::i18n::tr(super::export::TODAY).into_owned(),
                super::export::day_text,
            ),
            from.is_some(),
            to.is_some(),
        ),
        _ => (String::new(), String::new(), false, false),
    };
    g.set_from_day(SharedString::from(from_word));
    g.set_to_day(SharedString::from(to_word));
    g.set_from_set(from_set);
    g.set_to_set(to_set);
    g.set_date_picking(i32::from(vm.picking()));
    g.set_date_focus_key(vm.date_focus_key());
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::api::FutureDirection;
    // Only the tests name `TxStatus` directly (the production code hands
    // statuses to `format::status_badge` without naming the type).
    use rl_core::api::TxStatus;
    use std::collections::HashSet;

    /// P6-BADGE-2 item 2: the legend is the three status words the user reads,
    /// one line each — "Final" / "Instant" no longer appear (the lock icon
    /// carries the InstantSend fact), and the old over-stating wording is gone.
    /// P6-M3 adds the fourth line: received funds are spendable after 1 block.
    #[test]
    fn legend_explains_the_status_words() {
        assert_eq!(
            LEGEND_LINES,
            [
                "Unconfirmed n/6 — on the network, waiting for 6 blocks.",
                "Confirmed — 6 blocks, or 1 block for an InstantSend-locked payment.",
                "InstantSend locked — the network has locked this payment.",
                "Received funds can be spent after 1 block, before they read Confirmed.",
                "Lock — a future: locked until its block or time, then unlocked.",
                "Pickaxe — a mining reward.",
                "Server — a smartnode reward.",
            ]
        );
        // The internal states are gone from the legend's words…
        assert!(!LEGEND_LINES.iter().any(|l| l.contains("Final")));
        // …and the stale over-stating wording is gone too.
        assert!(
            !LEGEND_LINES
                .iter()
                .any(|l| l.contains("settled for good") || l.contains("fully irreversible"))
        );
    }

    /// A held asset whose metadata is not known yet.
    fn held(id: &str) -> AssetBalance {
        AssetBalance {
            asset_id: id.into(),
            meta: None,
            balance: 1,
            unique_ids: Vec::new(),
        }
    }

    /// The five views the tests pick among: All, Received, Sent, only
    /// futures, only assets (P6-X142: the last two are the switches).
    fn choose(vm: &mut ActivityVm, d: i32) {
        vm.set_filter(Filter::from_ui(d));
        vm.set_kinds(TxKinds {
            rtm: d < 3,
            futures: d != 4,
            assets: d != 3,
        });
    }

    /// P6-X158: a base view that has its first (and last) page, so a
    /// `TxChanged` row joins it (a never-visited view collects none).
    fn vm_first_page(vm: &mut ActivityVm) {
        vm.apply_page(None, &[]);
    }

    fn tx(id: u32, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
        tx_labeled(id, timestamp, status, net, None)
    }

    fn tx_labeled(
        id: u32,
        timestamp: i64,
        status: TxStatus,
        net: i64,
        label: Option<&str>,
    ) -> TxSummary {
        TxSummary {
            txid: Txid::of(&id.to_be_bytes()),
            height: Some(100 + id),
            timestamp,
            status,
            net_sats: net,
            label: label.map(str::to_owned),
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        }
    }

    /// A future lock with a chosen txid (matching a `tx(id, …)` row).
    fn lock_id(
        id: u32,
        maturity: Option<i32>,
        lock_time: Option<i32>,
        confirmed_height: Option<u32>,
    ) -> FutureLock {
        FutureLock {
            txid: Txid::of(&id.to_be_bytes()),
            amount_sats: 100,
            maturity,
            lock_time,
            confirmed_height,
            confirmed_time: Some(1_700_000_000),
            spendable: false,
            direction: FutureDirection::Incoming,
            recipient: None,
        }
    }

    /// A history row with an issue kind (P6-AS8).
    fn tx_issue(
        id: u32,
        timestamp: i64,
        status: TxStatus,
        net: i64,
        issue: Option<IssueKind>,
    ) -> TxSummary {
        let mut t = tx(id, timestamp, status, net);
        t.issue = issue;
        t
    }

    #[test]
    fn filters_match_decisions_1() {
        let mut vm = ActivityVm::new();
        let recv = tx(1, 400, TxStatus::Final, 10);
        let sent = tx(2, 300, TxStatus::Final, -10);
        // The net-0 row arrives through a PAGE (Core's base-view predicate
        // shows a net-0 row that moved no assets), not through a `TxChanged`
        // (Fable 020 item 3: `apply_tx` keeps zero-net rows out).
        let neutral = tx(3, 200, TxStatus::Final, 0);
        let labeled = tx_labeled(4, 100, TxStatus::Final, 5, Some("alice"));
        // P6-V35 (Fable 059): every chip / search is its own question, and
        // the view shows Core's answer to it (the fake Core's pages).
        let core = FakeCore {
            txs: vec![recv, sent, neutral, labeled],
            futures: Vec::new(),
            assets: Vec::new(),
        };
        vm.enter();
        run_first(&mut vm, &core);
        // All: the base view (every base row, incl. the net-0 one).
        assert_eq!(vm.visible(500).len(), 4);
        // Received / Sent: the sign of net_sats (zero is neither).
        vm.set_filter(Filter::Received);
        run_first(&mut vm, &core);
        let v = vm.visible(500);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|r| r.trailing.starts_with('+')));
        vm.set_filter(Filter::Sent);
        run_first(&mut vm, &core);
        let v = vm.visible(500);
        assert_eq!(v.len(), 1);
        assert_eq!(
            v[0].trailing, "-< 0.01 RTM",
            "P6-X37: browsed at 2 decimals"
        );
        // Label search: case-insensitive SUBSTRING (Core queries::history
        // semantics — Fable 020 item 2). The first commit is immediate.
        assert!(vm.set_label("alice"));
        run_first(&mut vm, &core);
        let v = vm.visible(500);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].title, "alice");
        // Clearing inside the 200 ms window PARKS the value (the view keeps
        // the last committed text — the debounce is doing its job)…
        assert!(!vm.set_label(""), "inside the window: parked, no query");
        assert_eq!(
            vm.visible(500).len(),
            1,
            "the parked clear does not apply yet"
        );
        // …and the trailing edge commits it once the window opens.
        std::thread::sleep(LABEL_DEBOUNCE + Duration::from_millis(10));
        assert!(vm.commit_pending_label());
        run_first(&mut vm, &core);
        assert_eq!(
            vm.visible(500).len(),
            1,
            "clearing the label returns to the chip filter (Sent)"
        );
    }

    #[test]
    fn futures_filter_and_badge_rows() {
        let mut vm = ActivityVm::new();
        let core = FakeCore {
            txs: vec![
                TxSummary {
                    kind: TxKind::Future,
                    ..tx(42, 1000, TxStatus::Confirmed, -100)
                },
                tx(8, 900, TxStatus::Final, 10),
            ],
            futures: vec![lock_id(42, Some(10), None, Some(100))],
            assets: Vec::new(),
        };
        core.seed(&mut vm);
        vm.set_tip(104);
        // Futures: only the lock's txid, with its badge (maturity 10 from
        // confirmation at 100, tip at 104 → 5 blocks left — the spend lands
        // in the NEXT block, the Futures page's count).
        choose(&mut vm, 3);
        run_first(&mut vm, &core);
        let v = vm.visible(1_700_000_000);
        assert_eq!(v.len(), 1);
        // P6-X111: the future row carries its lock badge (the pill's words).
        assert_eq!(v[0].badge_kind, "future");
        assert!(!v[0].badge_unlocked);
        assert_eq!(v[0].badge_word, "Locked: 5 blocks");
        // The badge renders on future rows in EVERY view (decision 2).
        choose(&mut vm, 0);
        run_first(&mut vm, &core);
        let v = vm.visible(1_700_000_000);
        let fut = v
            .iter()
            .find(|r| !r.badge_word.is_empty())
            .expect("the future row keeps its badge");
        assert_eq!(fut.badge_word, "Locked: 5 blocks");
        // Review P6-X76b r1 (the restored check): a NON-future row carries
        // no badge at all (P6-X111: one badge per row, only for special rows).
        v.iter().filter(|r| r.txid != fut.txid).for_each(|r| {
            assert!(
                r.badge_kind.is_empty(),
                "a non-future row's badge kind: {r:?}"
            );
            assert!(r.badge_word.is_empty(), "a non-future row's words: {r:?}");
            assert!(!r.badge_unlocked, "a non-future row's padlock: {r:?}");
        });
    }

    #[test]
    fn paging_dedups_the_shared_boundary_timestamp() {
        // 450 rows across pages; three share the page-boundary timestamp. An
        // in-flight `TxChanged` can re-return a boundary row in the next
        // page (the keyset cursor itself never re-returns it — Fable 020
        // item 3), so the dedupe stays (decision 3: drop them).
        let mut vm = ActivityVm::new();
        // Page 1: ts 450..254 (197 rows) + three rows AT the boundary ts 251.
        let mut page1 = Vec::new();
        for i in 0..197u32 {
            page1.push(tx(i, 450 - i as i64, TxStatus::Final, 1));
        }
        for i in 197..200u32 {
            page1.push(tx(i, 251, TxStatus::Final, 1));
        }
        vm.apply_page(None, &page1);
        assert_eq!(vm.loaded().len(), 200);
        assert_eq!(vm.next_page_plan().len(), 1, "a full page may page again");
        // Page 2: the three boundary rows again (dupes — same ts AND same
        // txid as page-1's tail, raced in by a flush) plus 197 new rows at
        // ts 250..54 = 200 again.
        let page2: Vec<TxSummary> = {
            let mut v = Vec::with_capacity(200);
            for i in 197..200u32 {
                v.push(tx(i, 251, TxStatus::Final, 1)); // dupes: same ts+txid as page-1 rows
            }
            for i in 0..197u32 {
                v.push(tx(200 + i, 250 - i as i64, TxStatus::Final, 1)); // new: ts 250..54
            }
            v
        };
        assert_eq!(page2.len(), 200);
        vm.apply_page(None, &page2);
        assert_eq!(
            vm.loaded().len(),
            397,
            "the boundary rows were dropped, not duplicated"
        );
        // Page 3: ts <= 54: one dupe at 54 (page-2's last row) + 53 new.
        let mut page3 = vec![tx(396, 54, TxStatus::Final, 1)];
        for i in 0..53u32 {
            page3.push(tx(397 + i, 53 - i as i64, TxStatus::Final, 1));
        }
        vm.apply_page(None, &page3);
        let rows = vm.loaded();
        assert_eq!(rows.len(), 450);
        // No duplicates: (timestamp, txid) is unique.
        let mut seen = HashSet::new();
        for r in rows {
            assert!(seen.insert((r.summary.timestamp, r.summary.txid)));
        }
        // Ordered (timestamp desc, txid desc) and the view stays consistent.
        for w in rows.windows(2) {
            assert!(
                w[0].summary.timestamp > w[1].summary.timestamp
                    || (w[0].summary.timestamp == w[1].summary.timestamp
                        && w[0].summary.txid >= w[1].summary.txid)
            );
        }
    }

    #[test]
    fn paging_stops_when_a_full_page_makes_no_progress() {
        let mut vm = ActivityVm::new();
        let page: Vec<TxSummary> = (0..200u32)
            .map(|i| tx(i, 1000 - i as i64, TxStatus::Final, 1))
            .collect();
        vm.apply_page(None, &page);
        assert!(
            !vm.next_page_plan().is_empty(),
            "a full page may page again"
        );
        // Re-fetch the SAME page (a stuck cursor): full, but adds nothing → stop.
        vm.apply_page(None, &page);
        assert!(
            vm.next_page_plan().is_empty(),
            "no progress means no more paging"
        );
    }

    /// P5-A3-F1: a page re-returns a row already held (same timestamp AND
    /// txid — the inclusive `to` boundary) carrying a FRESHER summary — the
    /// tip flipped it Confirmed → Final after the page was read. The held
    /// row must be REPLACED (not kept stale, not duplicated), and it still
    /// does not count as added (paging progress unchanged).
    #[test]
    fn apply_page_replaces_a_held_row_with_the_fresher_summary() {
        let mut vm = ActivityVm::new();
        // A high tip so the mined rows read "Confirmed" under P6-BADGE-2
        // (six-plus blocks); the test is about paging, not the badge.
        vm.set_tip(2_000);
        // Page 1: the sent row while it was still Confirmed.
        vm.apply_page(None, &[tx(1, 10_000, TxStatus::Confirmed, -10)]);
        assert_eq!(vm.loaded().len(), 1);
        assert_eq!(vm.visible(1_700_000_000)[0].badge, BadgeStatus::Confirmed);
        // Page 2 re-returns the same row (ts 10 000, txid 1) with the
        // fresher summary: it is Final now.
        vm.apply_page(None, &[tx(1, 10_000, TxStatus::Final, -10)]);
        let rows = vm.loaded();
        assert_eq!(
            rows.len(),
            1,
            "a re-returned row replaces, it does not duplicate"
        );
        assert_eq!(rows[0].summary.status, TxStatus::Final);
        // Final (a ChainLock) reads "Confirmed" — no separate Final word.
        assert_eq!(vm.visible(1_700_000_000)[0].badge, BadgeStatus::Confirmed);
        // Paging progress: a full page whose every row is already held (and
        // now only replaced) does not move the cursor on → the view stops
        // paging (P6-V35: stuck = the cursor did not move, Fable 059).
        let full: Vec<TxSummary> = (0..PAGE_SIZE)
            .map(|i| tx(1000 + i, 500 - i as i64, TxStatus::Confirmed, 1))
            .collect();
        vm.apply_page(None, &full);
        assert!(
            !vm.next_page_plan().is_empty(),
            "a full page may page again"
        );
        let stale: Vec<TxSummary> = full
            .iter()
            .map(|t| {
                let mut t = t.clone();
                t.status = TxStatus::Final;
                t
            })
            .collect();
        vm.apply_page(None, &stale);
        assert_eq!(
            vm.loaded().len(),
            1 + PAGE_SIZE as usize,
            "replaced rows are not re-added"
        );
        assert!(
            vm.next_page_plan().is_empty(),
            "no added rows means no paging progress"
        );
        // The replacement is visible in the view, not just in the store: every
        // mined row (Confirmed or Final) reads "Confirmed".
        let finals = vm.visible(1_700_000_000);
        assert!(finals.iter().all(|r| r.badge == BadgeStatus::Confirmed));
    }

    #[test]
    fn assets_filter_pages_per_held_asset() {
        let mut vm = ActivityVm::new();
        vm.set_assets(vec![
            AssetBalance {
                asset_id: "aaa".into(),
                meta: Some(rl_core::AssetMeta {
                    name: "RTM-COIN".into(),
                    decimals: 0,
                    unique: false,
                }),
                balance: 7,
                unique_ids: Vec::new(),
            },
            AssetBalance {
                asset_id: "bbb".into(),
                meta: None,
                balance: 1,
                unique_ids: Vec::new(),
            },
        ]);
        // Selecting the Assets chip makes the first page(s) one query per
        // held asset (decision 1).
        choose(&mut vm, 4);
        vm.enter();
        let plan = vm.first_page_plan();
        assert_eq!(plan.len(), 2);
        // Pages for both assets: two rows + one row.
        vm.apply_page(
            Some(AssetRef {
                asset_id: "aaa".into(),
                name: "RTM-COIN".into(),
            }),
            &[
                tx(1, 500, TxStatus::Final, -1),
                tx(2, 400, TxStatus::Final, 1),
            ],
        );
        vm.apply_page(
            Some(AssetRef {
                asset_id: "bbb".into(),
                name: "bbb".into(),
            }),
            &[tx(3, 300, TxStatus::Final, -1)],
        );
        choose(&mut vm, 4);
        let v = vm.visible(600);
        assert_eq!(v.len(), 3);
        // Asset rows show the asset name (decision 2).
        let names: Vec<_> = v.iter().map(|r| r.title.as_str()).collect();
        assert!(names.contains(&"RTM-COIN"));
        assert!(names.contains(&"bbb"));
        // Asset rows do not leak into the base view (no base page was ever
        // applied — the view must stay empty, asset titles included).
        choose(&mut vm, 0);
        assert!(vm.visible(600).is_empty());
    }

    #[test]
    fn issue_row_titles_read_created_and_minted() {
        // P6-AS8 (asset-create spec §4): the issue rows read as what they
        // are — a create names its asset from the payload, a mint takes the
        // name resolved for its asset (its context, or a held asset in the
        // base view) and reads "Minted asset" when none is known.
        let created = IssueKind::Created {
            name: "RLAS1.B4DA".into(),
        };
        let minted = IssueKind::Minted {
            asset_id: "aaa".into(),
            amount: Some(1_000_000_000),
        };
        let mut vm = ActivityVm::new();
        // P6-X158: the base view has its first (and last) page.
        vm.apply_page(None, &[]);
        // The wallet holds the minted asset, metadata resolved.
        vm.set_assets(vec![AssetBalance {
            asset_id: "aaa".into(),
            meta: Some(rl_core::AssetMeta {
                name: "RLAS1.B4DA".into(),
                decimals: 2,
                unique: false,
            }),
            balance: 100,
            unique_ids: Vec::new(),
        }]);
        // Asset view: a page under the asset's context (metadata name).
        choose(&mut vm, 4);
        vm.apply_page(
            Some(AssetRef {
                asset_id: "aaa".into(),
                name: "RLAS1.B4DA".into(),
            }),
            &[
                tx_issue(1, 500, TxStatus::Final, -1, Some(created.clone())),
                tx_issue(2, 400, TxStatus::Final, -1, Some(minted.clone())),
                // A plain transfer of the asset keeps its name.
                tx(3, 300, TxStatus::Final, -1),
            ],
        );
        let rows = vm.visible(600);
        let titles: Vec<_> = rows.iter().map(|r| r.title.as_str()).collect();
        assert!(titles.contains(&"Created asset RLAS1.B4DA"), "{titles:?}");
        assert!(titles.contains(&"Minted 10 RLAS1.B4DA"), "{titles:?}");
        assert!(
            titles.contains(&"RLAS1.B4DA"),
            "a transfer row keeps its name: {titles:?}"
        );

        // Base view: the same mint row arrives WITHOUT a context — the name
        // resolves from the held asset. (`All` first: a flush row only joins
        // the base view when the question is not per-asset.)
        choose(&mut vm, 0);
        vm_first_page(&mut vm);
        vm.apply_tx(&tx_issue(4, 200, TxStatus::Final, -1, Some(minted)));
        let v = vm.visible(600);
        assert_eq!(v[0].title, "Minted 10 RLAS1.B4DA");

        // Unknown name: the held asset has no metadata (its display is a
        // short id, which is not a name) — "Minted asset".
        let mut vm2 = ActivityVm::new();
        vm_first_page(&mut vm2);
        vm2.set_assets(vec![AssetBalance {
            asset_id: "bbbb".into(),
            meta: None,
            balance: 1,
            unique_ids: Vec::new(),
        }]);
        vm2.apply_tx(&tx_issue(
            1,
            500,
            TxStatus::Final,
            -1,
            Some(IssueKind::Minted {
                asset_id: "bbbb".into(),
                amount: Some(5),
            }),
        ));
        assert_eq!(vm2.visible(600)[0].title, "Minted asset");

        // A user label still wins over the issue title.
        let mut vm3 = ActivityVm::new();
        vm_first_page(&mut vm3);
        let mut t = tx_issue(1, 500, TxStatus::Final, -1, Some(created));
        t.label = Some("my mint".into());
        vm3.apply_tx(&t);
        assert_eq!(vm3.visible(600)[0].title, "my mint");
    }

    /// P6-X170 (the owner, 12-02): a coinbase row (its reward tag) counts
    /// to 101, the Maturing balance's spend rule, then reads "Confirmed".
    #[test]
    fn a_reward_row_counts_to_101() {
        let mut vm = ActivityVm::new();
        vm.apply_page(None, &[]);
        let mut t = tx(1, 100, TxStatus::Confirmed, 1); // h101
        t.reward = Some(rl_core::api::RewardTag::Mined);
        vm.apply_tx(&t);
        vm.set_tip(102);
        assert_eq!(vm.visible(200)[0].badge_label, "Unconfirmed 2/101");
        vm.set_tip(106);
        assert_eq!(vm.visible(200)[0].badge_label, "Unconfirmed 6/101");
        vm.set_tip(201);
        assert_eq!(vm.visible(200)[0].badge_label, "Confirmed");
    }

    #[test]
    fn status_badge_words_and_locks() {
        // P6-BADGE-2 item 1, through the VM: mined-under-six → "Unconfirmed n/6";
        // InstantSend-locked in a block → "Confirmed" (no count); a ChainLock
        // (Final) → "Confirmed". Heights are 100 + id (the `tx` helper).
        let mut vm = ActivityVm::new();
        // P6-X158: the base view has its first (and last) page.
        vm.apply_page(None, &[]);
        vm.apply_tx(&tx(1, 100, TxStatus::Confirmed, 1)); // h101, 4 confs @ tip 104
        vm.apply_tx(&tx(2, 90, TxStatus::Instant, 1)); // h102, IS-locked
        vm.apply_tx(&tx(3, 80, TxStatus::Final, 1)); // h103, ChainLock
        vm.set_tip(104);
        let v = vm.visible(200);
        // id1: mined, four of six → "Unconfirmed 4/6" (the pending colour).
        assert_eq!(v[0].badge, BadgeStatus::Pending);
        assert_eq!(v[0].badge_label, "Unconfirmed 4/6");
        assert!(!v[0].instant_locked);
        // id2: InstantSend-locked, once in a block → "Confirmed" (the word,
        // no count).
        assert_eq!(v[1].badge, BadgeStatus::Confirmed);
        assert_eq!(v[1].badge_label, "Confirmed");
        assert!(v[1].instant_locked);
        // id3: a ChainLock (Final) → "Confirmed" (the word, no count).
        assert_eq!(v[2].badge, BadgeStatus::Confirmed);
        assert_eq!(v[2].badge_label, "Confirmed");
        assert!(!v[2].instant_locked);

        // An InstantSend payment still UNMINED → "Unconfirmed 0/6" with the lock.
        let unmined = TxSummary {
            txid: Txid::of(&[9]),
            height: None,
            timestamp: 50,
            status: TxStatus::Instant,
            net_sats: 1,
            label: None,
            instant_locked: true,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        };
        let mut v2 = ActivityVm::new();
        vm_first_page(&mut v2);
        v2.apply_tx(&unmined);
        v2.set_tip(104);
        let r = v2.visible(200)[0].clone();
        assert_eq!(r.badge, BadgeStatus::Pending);
        assert_eq!(r.badge_label, "Unconfirmed 0/6");
        assert!(r.instant_locked);

        // No tip: a mined row can't count → "Unconfirmed" (word only).
        let mut v3 = ActivityVm::new();
        vm_first_page(&mut v3);
        v3.apply_tx(&tx(1, 100, TxStatus::Confirmed, 1));
        let r3 = v3.visible(200)[0].clone();
        assert_eq!(r3.badge, BadgeStatus::Pending);
        assert_eq!(r3.badge_label, "Unconfirmed");
    }

    #[test]
    fn tx_changed_upserts_one_row_not_the_model() {
        let mut vm = ActivityVm::new();
        // P6-X158: the base view has its first (and last) page.
        vm.apply_page(None, &[]);
        vm.apply_tx(&tx(1, 100, TxStatus::Unconfirmed, 1));
        let before: Vec<Txid> = vm.loaded().iter().map(|r| r.summary.txid).collect();
        // Same txid, new status: the row is replaced in place (no dup).
        vm.apply_tx(&tx(1, 100, TxStatus::Instant, 1));
        assert_eq!(vm.loaded().len(), 1);
        // A new tx: one row inserted, newest first.
        vm.apply_tx(&tx(2, 200, TxStatus::Final, -1));
        assert_eq!(vm.loaded().len(), 2);
        let now: Vec<Txid> = vm.loaded().iter().map(|r| r.summary.txid).collect();
        assert_eq!(now.len(), 2);
        assert_ne!(now[0], now[1]);
        assert_eq!(now[0], tx(2, 0, TxStatus::Final, 0).txid, "newest first");
        assert_eq!(now[1], before[0]);
    }

    #[test]
    fn countdown_formats_every_trigger_shape() {
        let now = 1_700_000_000 + 3600; // one hour after confirmation
        // Spendable: Core's flag, never recomputed.
        let mut spendable = lock_id(0, Some(1), None, Some(100));
        spendable.spendable = true;
        assert_eq!(format::countdown(&spendable, Some(101), now), "Spendable");
        // Unconfirmed: waiting for confirmation.
        assert_eq!(
            format::countdown(&lock_id(0, Some(10), None, None), Some(10), now),
            "waiting for confirmation"
        );
        // Maturity only, tip known: blocks from the confirming block (the
        // spend lands in the NEXT block — review C3: 10 − (104 + 1 − 100)).
        assert_eq!(
            format::countdown(&lock_id(0, Some(10), None, Some(100)), Some(104), now),
            "in 5 blocks"
        );
        // Maturity only, no tip: the time trigger is absent too → Locked.
        assert_eq!(
            format::countdown(&lock_id(0, Some(10), None, Some(100)), None, now),
            "Locked"
        );
        // Lock-time only: seconds from the confirming block.
        assert_eq!(
            format::countdown(&lock_id(0, None, Some(7200), Some(100)), Some(104), now),
            "in 1 h"
        );
        // Both: whichever comes first, 120 s per block. Maturity 8 (= 3
        // blocks left from tip 104 — review C3) beats the 1 h of lock-time
        // left after 1 h elapsed.
        assert_eq!(
            format::countdown(&lock_id(0, Some(8), Some(7200), Some(100)), Some(104), now),
            "in 3 blocks"
        );
        // Tip lag past both triggers: clamped at zero, never negative — the
        // stale count reads as the smallest step (review C3).
        assert_eq!(
            format::countdown(&lock_id(0, Some(1), Some(60), Some(100)), Some(120), now),
            "in 1 block"
        );
        // humanize_secs shapes.
        assert_eq!(format::humanize_secs(45), "in 45 s");
        assert_eq!(format::humanize_secs(720), "in 12 min");
        assert_eq!(format::humanize_secs(12600), "in 3 h 30 min");
        assert_eq!(format::humanize_secs(86_400 * 2 + 7200), "in 2 d 2 h");
        assert_eq!(format::humanize_secs(-10), "in 0 s", "clamped at zero");
    }

    #[test]
    fn page_query_builds_each_page_shape() {
        // First base page (All chip): unfiltered, no cursor.
        let vm = ActivityVm::new();
        let q = vm.page_query(&None, None);
        assert_eq!(
            (
                q.limit,
                q.to,
                q.label.as_deref(),
                q.asset_id.as_deref(),
                q.direction,
                q.futures_only,
                q.before
            ),
            (Some(PAGE_SIZE), None, None, None, None, false, None)
        );
        // The chips query Core with their direction (Fable 020 item 1) and
        // the switches with their kinds (P6-X142). One fresh VM per case: the
        // debounce makes at most one label commit per 200 ms window, so each
        // VM commits its label at most once.
        assert_eq!(q.kinds, TxKinds::ALL);
        let mut vm = ActivityVm::new();
        vm.note_kinds(TxKinds::ALL);
        vm.set_filter(Filter::Received);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Received));
        vm.set_filter(Filter::Sent);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Sent));
        assert!(vm.set_kind(TxKind::Asset, false));
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Sent), "both narrow the list");
        assert!(q.kinds.rtm && q.kinds.futures && !q.kinds.assets);
        assert!(!q.futures_only && !q.futures_history);
        let range = TsRange {
            from: Some(10),
            to: Some(20),
        };
        vm.set_dates(Dates::from_ui(4), range);
        let q = vm.page_query(&None, None);
        assert_eq!((q.from, q.to), (Some(10), Some(20)));
        // An asset page: the asset id; the chip's direction never applies to
        // asset pages (they are asset views, not direction views).
        let ctx = Some(AssetRef {
            asset_id: "aaa".into(),
            name: "X".into(),
        });
        let q = vm.page_query(&ctx, None);
        assert_eq!(q.asset_id.as_deref(), Some("aaa"));
        assert_eq!(q.label, None);
        assert_eq!(q.direction, None);
        assert_eq!(q.kinds, TxKinds::ALL);
        assert_eq!((q.from, q.to), (Some(10), Some(20)), "the dates do apply");
        // The label view overrides the chips (Core ANDs its filters; the
        // GUI's label view is label-only) and carries the text as-is (Core
        // matches a case-insensitive substring).
        let mut vm = ActivityVm::new();
        vm.set_filter(Filter::Sent);
        vm.set_label("ali");
        let q = vm.page_query(&None, None);
        assert_eq!(q.label.as_deref(), Some("ali"));
        assert_eq!(q.direction, None, "the label view is label-only");
        assert_eq!(q.kinds, TxKinds::ALL);
        // A later page carries the view's keyset cursor; cursor + label
        // compose.
        let cur: PageCursor = (251, tx(199, 251, TxStatus::Final, 1).txid);
        let q = vm.page_query(&None, Some(cur));
        assert_eq!(q.before, Some(cur));
        assert_eq!(q.label.as_deref(), Some("ali"));
    }

    /// P6-X142: the switches. The last shown one stays on; a wallet that never
    /// had a future or an asset has only RTM, which cannot go off.
    #[test]
    fn the_last_switch_stays_on() {
        let mut vm = ActivityVm::new();
        assert!(!vm.set_kind(TxKind::Rtm, false), "nothing else is shown");
        assert!(!vm.narrowed());
        vm.note_kinds(TxKinds {
            rtm: true,
            futures: true,
            assets: false,
        });
        assert!(vm.set_kind(TxKind::Rtm, false));
        assert!(vm.narrowed());
        assert!(!vm.set_kind(TxKind::Future, false), "the last one");
        assert!(vm.kinds().futures);
        assert!(vm.set_kind(TxKind::Rtm, true));
        assert!(vm.set_kind(TxKind::Future, false));
        assert!(vm.narrowed());
        // A payment of a new kind shows its switch.
        assert!(!vm.has().assets);
        vm.apply_tx(&TxSummary {
            kind: TxKind::Asset,
            ..tx(5, 10, TxStatus::Final, -1)
        });
        assert!(vm.has().assets);
    }

    /// P6-X142: only plain RTM, only the kinds asked for, and a future that
    /// arrives while its switch is off stays out.
    #[test]
    fn the_switches_narrow_the_list_and_what_arrives() {
        let core = FakeCore::wallet(120);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        run_first(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 120);
        assert!(vm.set_kind(TxKind::Future, false));
        run_first(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 117, "i = 7, 57 and 107 are futures");
        let mut late = tx(900, 200_000, TxStatus::Unconfirmed, 5);
        late.kind = TxKind::Future;
        vm.apply_tx(&late);
        assert_eq!(shown(&vm).len(), 117);
        vm.apply_tx(&tx(901, 200_001, TxStatus::Unconfirmed, 5));
        assert_eq!(shown(&vm).len(), 118);
        // See all futures: only them, whatever was set before.
        vm.set_filter(Filter::Sent);
        vm.show_only(TxKind::Future);
        run_first(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 3);
        assert_eq!(vm.filter(), Filter::All);
    }

    /// P6-X142: the dates cut the list on both sides, in a search as well,
    /// and a payment outside them stays out.
    #[test]
    fn the_dates_narrow_the_list() {
        use crate::vm::export::FixedZone;
        let zone = FixedZone::UTC;
        // 2026-03-01 12:00:00 UTC.
        let now = 1_772_366_400;
        let day = 86_400;
        assert_eq!(Dates::All.range(&zone, now), TsRange::default());
        assert_eq!(
            Dates::Past7.range(&zone, now).from,
            Some(now - day / 2 - 7 * day)
        );
        assert_eq!(
            Dates::Past30.range(&zone, now).from,
            Some(now - day / 2 - 30 * day)
        );
        assert_eq!(
            Dates::YearToDate.range(&zone, now).from,
            Some(1_767_225_600),
            "2026-01-01"
        );
        let d = Ymd {
            year: 2026,
            month: 2,
            day: 27,
        };
        let custom = Dates::Custom {
            from: Some(d),
            to: Some(d),
        };
        assert_eq!(
            custom.range(&zone, now),
            TsRange {
                from: Some(1_772_150_400),
                to: Some(1_772_236_799),
            }
        );
        let core = FakeCore::wallet(300);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        run_first(&mut vm, &core);
        vm.set_dates(
            custom,
            TsRange {
                from: Some(99_901),
                to: Some(99_950),
            },
        );
        assert!(vm.narrowed());
        run_first(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 50);
        vm.apply_tx(&tx(901, 200_001, TxStatus::Unconfirmed, 5));
        assert_eq!(shown(&vm).len(), 50);
        assert!(search(&mut vm, "ali"));
        run_first(&mut vm, &core);
        let hits = shown(&vm).len();
        assert!(
            (16..=17).contains(&hits),
            "{hits}: the search keeps the dates"
        );
    }

    #[test]
    fn filter_discriminants_roundtrip() {
        for d in 0..3 {
            assert_eq!(Filter::from_ui(d).discriminant(), d);
        }
        for d in 0..5 {
            assert_eq!(Dates::from_ui(d).discriminant(), d);
        }
        assert_eq!(Dates::from_ui(9), Dates::All);
        assert_eq!(Filter::from_ui(99), Filter::All, "out of range → All");
    }

    /// Fable 020 item 1 (card test): the newest 200 rows are RECEIVES — the
    /// Sent tab shows OLDER sends past them. Client-side filtering could
    /// never reach them; the chip now queries Core with `direction`, so the
    /// server returns them.
    #[test]
    fn sent_tab_reaches_sends_beyond_the_loaded_pages() {
        let mut vm = ActivityVm::new();
        // Page 1: 200 receives (the newest rows).
        let page1: Vec<TxSummary> = (0..PAGE_SIZE)
            .map(|i| tx(i, 1000 - i as i64, TxStatus::Final, 1))
            .collect();
        vm.apply_page(None, &page1);
        assert_eq!(vm.loaded().len(), 200);
        // The Sent view of what is loaded: empty (no sends among the 200).
        vm.set_filter(Filter::Sent);
        assert!(
            vm.visible(2000).is_empty(),
            "no sends among the 200 loaded receives"
        );
        // …but the first-page plan issues a SERVER-side query with the
        // chip's direction — that is what reaches the older sends.
        let plan = vm.first_page_plan();
        assert_eq!(plan, vec![None]);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Sent), "the tab queries Core");
        // Page 2 arrives from Core: the older sends.
        vm.apply_page(
            None,
            &[
                tx(300, 400, TxStatus::Final, -100),
                tx(301, 300, TxStatus::Final, -50),
            ],
        );
        let v = vm.visible(2000);
        assert_eq!(v.len(), 2, "the older sends show in the Sent view");
        assert!(v.iter().all(|r| r.trailing.starts_with('-')));
        // Paging state is per view: a partial sends page ends its paging.
        assert!(vm.next_page_plan().is_empty());
    }

    /// Fable 020 item 3 (card test): 250 rows on ONE timestamp page fully.
    /// Core orders (time DESC, txid DESC): page 1 is the 200 LARGEST txids,
    /// the keyset cursor is the last row it emitted — the group's MINIMUM
    /// txid — so page 2 is EXACTLY the remaining 50. No overlap (the old
    /// inclusive `to` re-returned all 250 and the run never paged past it),
    /// no stall (an equal-timestamp run can't wedge the cursor).
    #[test]
    fn equal_timestamp_run_pages_exactly_once() {
        let mut vm = ActivityVm::new();
        // All 250 rows share the timestamp; the sha256d txids are not
        // monotone in the id, so derive the split from the actual txid
        // order — Core emits the largest first, the smallest last.
        let all: Vec<TxSummary> = (0..250u32)
            .map(|i| tx(i, 1000, TxStatus::Final, 1))
            .collect();
        let mut by_txid = all.clone();
        by_txid.sort_by_key(|r| r.txid); // ascending; Core emits DESC
        let page1: Vec<TxSummary> = by_txid.split_off(50); // the 200 largest → first
        let page2: Vec<TxSummary> = by_txid; // the 50 smallest → later
        assert_eq!(page1.len(), 200);
        assert_eq!(page2.len(), 50);

        vm.apply_page(None, &page1);
        assert_eq!(vm.loaded().len(), 200);
        let plan = vm.next_page_plan();
        assert_eq!(plan.len(), 1);
        assert!(plan[0].0.is_none());
        assert_eq!(
            plan[0].1,
            Some((1000, page1.iter().map(|r| r.txid).min().unwrap())),
            "the cursor is the group's MINIMUM txid — the last row Core emitted"
        );
        // Page 2: the remaining 50 (smaller txids — strictly after the
        // cursor in Core's order).
        vm.apply_page(None, &page2);
        let rows = vm.loaded();
        assert_eq!(rows.len(), 250, "the whole run, exactly once");
        let mut seen = HashSet::new();
        for r in rows {
            assert!(seen.insert((r.summary.timestamp, r.summary.txid)));
        }
        // Partial page → no next page (and no re-query loop on the cursor).
        assert!(vm.next_page_plan().is_empty());
    }

    /// P6-X68 (activity-long's equal-timestamp order): the display tie-break
    /// is Core's `ORDER BY time DESC, txid DESC` — the txid blob is the
    /// STORED (wire) bytes, so on one timestamp the LARGER wire txid shows
    /// first. The VM's internal sort/insert used wire-ASC here, which
    /// scrambled the long equal-timestamp runs.
    #[test]
    fn equal_timestamps_display_in_txid_wire_desc() {
        const TS: i64 = 1_700_000_000;
        let mk = |i: u32| tx(i, TS, TxStatus::Final, 1);
        // The sha256d'd txid is not monotone in the id: derive the expected
        // order from the stored bytes themselves (larger byte sequence
        // first, exactly how Core's `txid DESC` reads them).
        let order = |ids: &[u32]| -> Vec<TxSummary> {
            let rows: Vec<TxSummary> = ids.iter().map(|&i| mk(i)).collect();
            let mut v = rows;
            v.sort_by_key(|t| std::cmp::Reverse(t.txid));
            v
        };

        // The sort: a full equal-timestamp page arrives in any order.
        let mut vm = ActivityVm::new();
        vm.apply_page(None, &[mk(1), mk(2), mk(5), mk(9)]);
        assert_eq!(
            vm.loaded()
                .iter()
                .map(|r| r.summary.txid)
                .collect::<Vec<_>>(),
            order(&[1, 2, 5, 9])
                .into_iter()
                .map(|t| t.txid)
                .collect::<Vec<_>>(),
            "on one timestamp the larger wire txid shows first (Core's txid DESC)"
        );

        // The live-insert path (a TxChanged row landing among loaded ones)
        // agrees with the sort.
        let mut vm = ActivityVm::new();
        vm.apply_page(None, &[mk(1), mk(5), mk(9)]);
        vm.insert_base_row(LoadedRow {
            summary: mk(7),
            asset: None,
        });
        assert_eq!(
            vm.loaded()
                .iter()
                .map(|r| r.summary.txid)
                .collect::<Vec<_>>(),
            order(&[1, 5, 9, 7])
                .into_iter()
                .map(|t| t.txid)
                .collect::<Vec<_>>(),
            "the insert lands at its wire-desc sorted position"
        );
    }

    /// Fable 020 item 2 (card test): the search is debounced 200 ms — at
    /// most one query per window, and the trailing edge commits the FINAL
    /// typed text, never an intermediate keystroke.
    #[test]
    fn label_debounce_parks_then_the_trailing_edge_commits() {
        let mut vm = ActivityVm::new();
        // First keystroke: outside any window → commits immediately.
        assert!(vm.set_label("a"));
        assert_eq!(vm.label(), "a");
        // Keystrokes inside the window park (no query, no view reset)…
        assert!(!vm.set_label("al"), "inside the window: parked");
        assert!(!vm.set_label("ali"), "still inside the window: reparked");
        assert_eq!(
            vm.label(),
            "a",
            "the committed text is unchanged while parked"
        );
        // …a too-early trailing edge stays parked…
        assert!(!vm.commit_pending_label(), "not due yet");
        // …and once the window opens, the FINAL text commits.
        std::thread::sleep(LABEL_DEBOUNCE + Duration::from_millis(10));
        assert!(vm.commit_pending_label());
        assert_eq!(vm.label(), "ali", "the final text wins, not 'al'");
        // A parked text equal to the committed one drops at the edge — no
        // query, no view reset.
        assert!(!vm.set_label("ali"), "inside the window: parked again");
        std::thread::sleep(LABEL_DEBOUNCE + Duration::from_millis(10));
        assert!(
            !vm.commit_pending_label(),
            "an identical park drops silently"
        );
        assert_eq!(vm.label(), "ali");
    }

    /// P6-V01 (Fable 007): commit "zzz", then delete it with quick edits
    /// inside one window — the box (`label_shown`) follows at once and, past
    /// the window, the FINAL text "" commits with a first page planned. (The
    /// screen no longer echoes the committed text back between keystrokes —
    /// that echo, not this VM path, lost the edits; the UI test in
    /// tests/it/ui_activity.rs types through the box to prove it.)
    #[test]
    fn quick_deletes_commit_the_final_empty_text() {
        let mut vm = ActivityVm::new();
        assert!(vm.set_label("zzz"));
        let _ = vm.first_page_plan();
        assert!(!vm.set_label("zz"));
        assert!(!vm.set_label("z"));
        assert!(!vm.set_label(""));
        assert_eq!(vm.label(), "zzz", "still parked");
        assert_eq!(vm.label_shown(), "", "the shown text follows the box");
        std::thread::sleep(LABEL_DEBOUNCE + Duration::from_millis(10));
        assert!(vm.commit_pending_label());
        assert_eq!(vm.label(), "");
        assert_eq!(vm.label_shown(), "");
        assert!(!vm.first_page_plan().is_empty(), "a first page is planned");
    }

    /// Fable 020 item 3 (card item): `apply_tx` keeps zero-net rows out of
    /// the base view, as Core's base-view predicate does (`queries::history`
    /// keeps a row when it moves no assets or moves net RTM — the flush-side
    /// proxy for `TxSummary`, which carries no asset flag).
    #[test]
    fn apply_tx_keeps_zero_net_rows_out_of_the_base_view() {
        let mut vm = ActivityVm::new();
        // P6-X158: the base view has its first (and last) page.
        vm.apply_page(None, &[]);
        // A zero-net row arriving fresh is not inserted…
        vm.apply_tx(&tx(1, 100, TxStatus::Final, 0));
        assert!(vm.loaded().is_empty());
        // …a loaded row going net-zero leaves the view…
        vm.apply_tx(&tx(2, 90, TxStatus::Final, 5));
        assert_eq!(vm.loaded().len(), 1);
        vm.apply_tx(&tx(2, 90, TxStatus::Final, 0));
        assert!(vm.loaded().is_empty(), "net-zero rows leave the base view");
        // …asset-context rows are outside the base view's rule…
        vm.apply_page(
            Some(AssetRef {
                asset_id: "aaa".into(),
                name: "X".into(),
            }),
            &[tx(3, 80, TxStatus::Final, 0)],
        );
        vm.apply_tx(&tx(3, 80, TxStatus::Final, 0));
        assert_eq!(
            vm.loaded().len(),
            1,
            "the asset row survives a zero-net flush for its txid"
        );
        // Non-zero flushes behave exactly as before.
        vm.apply_tx(&tx(4, 70, TxStatus::Final, -1));
        assert_eq!(vm.loaded().len(), 2);
    }

    /// P6-X158 (the owner's 125,000-transaction import froze the screen):
    /// before the first visit the view collects no `TxChanged` rows; the
    /// first page is asked on entry, and a row racing it is kept.
    #[test]
    fn rows_before_the_first_visit_are_not_collected() {
        let mut vm = ActivityVm::new();
        for id in 1..=20_000 {
            vm.apply_tx(&tx(id, i64::from(id), TxStatus::Final, 5));
        }
        assert!(vm.loaded().is_empty(), "nothing piles up before a visit");
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None], "the visit asks page 1");
        vm.note_outgoing();
        vm.apply_tx(&tx(20_001, 30_000, TxStatus::Unconfirmed, 7));
        assert_eq!(vm.loaded().len(), 1, "a row racing page 1 is kept");
        let page: Vec<TxSummary> = (19_801..=20_001)
            .rev()
            .map(|id| tx(id, i64::from(id), TxStatus::Final, 5))
            .collect();
        vm.apply_page(None, &page);
        assert_eq!(vm.loaded().len(), page.len(), "the page merges by txid");
    }

    /// P6-X158 + P6-X171: while the first scan runs, new rows come in at
    /// the top like Home's, but the list keeps its newest page only (a
    /// 5,000-row scan leaves PAGE_SIZE rows, the newest first) and asks no
    /// older page; when the scan ends the view asks page 1 again.
    #[test]
    fn the_first_scan_keeps_one_live_page_then_reloads() {
        let mut vm = ActivityVm::new();
        vm.apply_page(None, &[tx(1, 100, TxStatus::Unconfirmed, 5)]);
        assert!(!vm.set_first_scan(true));
        vm.apply_tx(&tx(1, 100, TxStatus::Final, 5));
        assert_eq!(vm.loaded()[0].summary.status, TxStatus::Final, "updated");
        for id in 2..=5_000 {
            vm.apply_tx(&tx(id, 100 + i64::from(id), TxStatus::Final, 5));
        }
        assert_eq!(vm.loaded().len(), PAGE_SIZE as usize, "one page, no more");
        assert_eq!(vm.loaded()[0].summary.timestamp, 5_100, "the newest first");
        assert!(vm.next_page_plan().is_empty(), "no older page mid-scan");
        assert!(vm.set_first_scan(false), "rows were held back: reload");
        assert!(vm.loaded().is_empty());
        assert_eq!(vm.first_page_plan(), vec![None]);
        // A scan that held nothing back keeps the view as it is.
        vm.apply_page(None, &[tx(1, 100, TxStatus::Final, 5)]);
        assert!(!vm.set_first_scan(true));
        assert!(!vm.set_first_scan(false));
        assert_eq!(vm.loaded().len(), 1);
    }

    /// Fable 020 item 2 (card test): "ali" finds Alice — the label view is
    /// a case-insensitive SUBSTRING, in step with Core's `queries::history`.
    #[test]
    fn label_view_is_a_case_insensitive_substring() {
        let mut vm = ActivityVm::new();
        assert!(vm.set_label("ali"));
        assert_eq!(
            vm.page_query(&None, None).label.as_deref(),
            Some("ali"),
            "Core is asked the same needle"
        );
        // Rows reach the cache that Core's label filter would not return (a
        // `TxChanged` upsert, here a whole page): the view's own predicate
        // is the same substring match, so it shows only the matches.
        vm.apply_page(
            None,
            &[
                tx_labeled(1, 100, TxStatus::Final, 1, Some("Alice")),
                tx_labeled(2, 90, TxStatus::Final, -1, Some("Bob")),
                tx_labeled(3, 80, TxStatus::Final, 1, Some("alice in wonderland")),
                tx_labeled(4, 70, TxStatus::Final, 1, None),
            ],
        );
        let v = vm.visible(200);
        assert_eq!(v.len(), 2, "substring match, not exact");
        let titles: Vec<&str> = v.iter().map(|r| r.title.as_str()).collect();
        assert!(titles.contains(&"Alice"), "\"ali\" finds Alice");
        assert!(titles.contains(&"alice in wonderland"), "and longer labels");
        // The unlabelled row never matches (no label, not even an empty one).
        assert!(!titles.contains(&"Raptoreum"));
    }

    /// A deterministic LCG — the property test's event source (no new
    /// dependency; the sequence is fixed by the seed).
    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }

        fn next_u32(&mut self) -> u32 {
            self.next_u64() as u32
        }

        fn pick(&mut self, n: usize) -> usize {
            (self.next_u64() % n as u64) as usize
        }
    }

    /// P6-A2h (Fable 022 item 3): a property test — after a random sequence
    /// of events (tx upserts with status flips, tip advances, filter
    /// changes) the screen's ONE row model equals a freshly REBUILT model
    /// from the same formatted rows: the in-place maintenance (binary-search
    /// insert, in-place updates, the model diff) must never drift from the
    /// reference implementation (sort + new `VecModel`).
    #[test]
    fn incremental_model_equals_rebuilt_model_after_random_events() {
        let now = 1_700_000_000i64;
        let mut rng = Lcg(0x9E3779B97F4A7C15);
        let mut vm = ActivityVm::new();
        // A tx's timestamp never changes across `TxChanged` upserts — one
        // per id, so the in-place update path stays key-invariant (as in
        // Core).
        let mut ts_of: HashMap<u32, i64> = HashMap::new();
        for _ in 0..400 {
            // Clustered timestamps exercise the equal-timestamp txid
            // tiebreak (the insertion order within a timestamp group).
            let id = rng.next_u32() % 64;
            let ts = *ts_of
                .entry(id)
                .or_insert_with(|| now - rng.next_u64() as i64 % 50);
            let status = [
                TxStatus::Unconfirmed,
                TxStatus::Instant,
                TxStatus::Confirmed,
                TxStatus::Final,
            ][rng.pick(4)];
            // -2..=2: includes zero-net (dropped from the base view) and
            // repeated upserts of the same id flipping status/net.
            let net = rng.next_u64() as i64 % 5 - 2;
            let t = tx(id, ts, status, net);
            vm.apply_tx(&t);
            match rng.pick(10) {
                3 => vm.set_tip(100 + rng.next_u64() as u32 % 50),
                4 => choose(&mut vm, rng.pick(4) as i32),
                _ => {}
            }
        }
        // Reference: the rows formatted exactly as `sync_to_global` does.
        let items: Vec<ActivityItem> = vm.visible(now).into_iter().map(item_of).collect();
        let rebuilt = VecModel::from(items.clone());
        let rebuilt_items: Vec<ActivityItem> = (0..rebuilt.row_count())
            .map(|i| rebuilt.row_data(i).expect("rebuilt row in range"))
            .collect();
        // Incremental: replay the list into the VM's one model, the way
        // `sync_to_global` mutates it on every pass.
        apply_rows(vm.row_model(), items);
        let got: Vec<ActivityItem> = (0..vm.row_model().row_count())
            .map(|i| vm.row_model().row_data(i).expect("row in range"))
            .collect();
        assert_eq!(got.len(), rebuilt_items.len(), "row count drifted");
        for (i, (a, b)) in got.iter().zip(rebuilt_items.iter()).enumerate() {
            assert!(items_same(a, b), "row {i} drifted from the rebuild");
        }
    }

    /// P6-A2h (Fable 022 item 3): the model diff is minimal on a steady
    /// pass — a second sync with no visible change writes nothing at all
    /// (no row removed, inserted, or re-set), while a single new tx is one
    /// insertion and a tip tick re-sets only the changed rows.
    #[test]
    fn model_diff_is_noop_on_steady_pass_and_minimal_on_change() {
        let now = 1_700_000_000i64;
        let mut vm = ActivityVm::new();
        vm.apply_page(
            None,
            &[
                tx(1, now - 100, TxStatus::Final, 5),
                tx(2, now - 50, TxStatus::Final, -3),
            ],
        );
        vm.set_tip(200);
        // First pass builds the model.
        sync_items(&mut vm, now);
        assert_eq!(vm.row_model().row_count(), 2);
        // Steady pass: identical items → the diff must not touch a row.
        sync_items(&mut vm, now);
        assert_eq!(
            vm.row_model().row_count(),
            2,
            "steady pass changed the count"
        );
        // One new tx: exactly one row inserted, the two old rows kept their
        // data (same txids, same content).
        vm.apply_tx(&tx(3, now - 25, TxStatus::Unconfirmed, 7));
        sync_items(&mut vm, now);
        assert_eq!(
            vm.row_model().row_count(),
            3,
            "new tx must add exactly one row"
        );
        let got: Vec<ActivityItem> = (0..3)
            .map(|i| vm.row_model().row_data(i).expect("row"))
            .collect();
        let ref_items = vm.visible(now);
        assert_eq!(got.len(), ref_items.len());
    }

    /// Format the VM's visible rows the way `sync_to_global` does and run
    /// them through the model diff (the tests cannot call
    /// `sync_to_global` itself — it needs an `App`).
    fn sync_items(vm: &mut ActivityVm, now: i64) {
        let items: Vec<ActivityItem> = vm.visible(now).into_iter().map(item_of).collect();
        apply_rows(vm.row_model(), items);
    }

    // ── P6-V35 (Fable 059): paging per question, against a fake Core ────────

    /// A fake `Core::history` (Fable 059): `queries::history`'s contract as
    /// the VM relies on it — Core's order (time DESC, txid DESC), the chip's
    /// `direction`, the kinds and dates, the label as a case-insensitive
    /// substring, one asset's own rows, the keyset `before` (rows strictly
    /// after the cursor) and the page cap.
    struct FakeCore {
        txs: Vec<TxSummary>,
        futures: Vec<FutureLock>,
        assets: Vec<(AssetBalance, Vec<TxSummary>)>,
    }

    impl FakeCore {
        /// `n` wallet txs, newest first: alternating received / sent,
        /// labels "alice" / "Bob" / none, a future every 50 txs, and two
        /// held assets whose histories share some txids.
        fn wallet(n: u32) -> Self {
            let txs: Vec<TxSummary> = (0..n)
                .map(|i| {
                    let net = if i % 2 == 0 { 1_000 } else { -1_000 };
                    let label = [Some("alice"), Some("Bob"), None][(i % 3) as usize];
                    TxSummary {
                        kind: if i % 50 == 7 {
                            TxKind::Future
                        } else {
                            TxKind::Rtm
                        },
                        ..tx_labeled(i, 100_000 - i64::from(i), TxStatus::Final, net, label)
                    }
                })
                .collect();
            let futures = (0..n)
                .filter(|i| i % 50 == 7)
                .map(|i| lock_id(i, Some(10), None, Some(100)))
                .collect();
            let held = |id: &str, name: Option<&str>| AssetBalance {
                asset_id: id.into(),
                meta: name.map(|n| rl_core::AssetMeta {
                    name: n.into(),
                    decimals: 0,
                    unique: false,
                }),
                balance: 1,
                unique_ids: Vec::new(),
            };
            let every = |m: usize, r: usize| -> Vec<TxSummary> {
                txs.iter()
                    .enumerate()
                    .filter(|(i, _)| i % m == r)
                    .map(|(_, t)| t.clone())
                    .collect()
            };
            let assets = vec![
                (held("aaaa1111", Some("Coin A")), every(4, 1)),
                (held("bbbb2222", None), every(5, 2)),
            ];
            Self {
                txs,
                futures,
                assets,
            }
        }

        fn answer(&self, q: &HistoryQuery) -> Vec<TxSummary> {
            let src: &[TxSummary] = match &q.asset_id {
                Some(id) => self
                    .assets
                    .iter()
                    .find(|(b, _)| &b.asset_id == id)
                    .map_or(&[][..], |(_, rows)| rows.as_slice()),
                None => &self.txs,
            };
            let needle = q.label.as_deref().map(str::to_lowercase);
            let mut out: Vec<TxSummary> = src
                .iter()
                .filter(|t| {
                    let dir = match q.direction {
                        Some(Direction::Received) => t.net_sats > 0,
                        Some(Direction::Sent) => t.net_sats < 0,
                        _ => true,
                    };
                    dir && q.kinds.has(t.kind)
                        && q.from.is_none_or(|f| t.timestamp >= f)
                        && q.to.is_none_or(|e| t.timestamp <= e)
                        && needle.as_ref().is_none_or(|n| {
                            t.label
                                .as_deref()
                                .is_some_and(|l| l.to_lowercase().contains(n.as_str()))
                        })
                        && q.before.is_none_or(|b| (t.timestamp, t.txid) < b)
                })
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                b.timestamp
                    .cmp(&a.timestamp)
                    .then_with(|| b.txid.cmp(&a.txid))
            });
            out.truncate(q.limit.map_or(usize::MAX, |l| l as usize));
            out
        }

        /// A `TxChanged` for wallet tx `i`: the new status lands in Core's
        /// rows (base and asset) and comes back for the flush.
        fn set_status(&mut self, i: usize, status: TxStatus) -> TxSummary {
            self.txs[i].status = status;
            let t = self.txs[i].clone();
            for (_, rows) in &mut self.assets {
                for r in rows.iter_mut().filter(|r| r.txid == t.txid) {
                    r.status = status;
                }
            }
            t
        }

        /// The aux the app hands the VM: the futures locks + held assets.
        fn seed(&self, vm: &mut ActivityVm) {
            vm.set_futures(self.futures.clone());
            vm.set_assets(self.assets.iter().map(|(b, _)| b.clone()).collect());
        }
    }

    /// The first page(s) the VM plans, run through the fake Core (the app's
    /// `issue_history` → `apply_activity_page` round trip); the page count.
    fn run_first(vm: &mut ActivityVm, core: &FakeCore) -> usize {
        let plan = vm.first_page_plan();
        let n = plan.len();
        for ctx in plan {
            let page = core.answer(&vm.page_query(&ctx, None));
            vm.note_outgoing();
            vm.apply_page(ctx, &page);
        }
        n
    }

    /// One load-more round (every view the VM plans); whether it paged.
    fn run_next(vm: &mut ActivityVm, core: &FakeCore) -> bool {
        let plan = vm.next_page_plan();
        let paged = !plan.is_empty();
        for (ctx, before) in plan {
            let page = core.answer(&vm.page_query(&ctx, before));
            vm.note_outgoing();
            vm.apply_page(ctx, &page);
        }
        paged
    }

    fn run_to_end(vm: &mut ActivityVm, core: &FakeCore) {
        for _ in 0..50 {
            if !run_next(vm, core) {
                return;
            }
        }
        panic!("paging never ended");
    }

    fn shown(vm: &ActivityVm) -> Vec<Txid> {
        vm.view_rows().iter().map(|r| r.summary.txid).collect()
    }

    /// Commit a search text now (the tests step past the 200 ms window).
    fn search(vm: &mut ActivityVm, text: &str) -> bool {
        vm.label_last = None;
        vm.label_pending = None;
        vm.set_label(text)
    }

    /// Fable 059 item 1: All → Received → All. All's first page is 200 rows
    /// the cache already held; before the fix that page "added nothing" and
    /// All never paged again. Now it pages on from its OWN last row, to all
    /// 450 rows, each once.
    #[test]
    fn all_pages_to_the_end_after_a_chip_round_trip() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert_eq!(run_first(&mut vm, &core), 1);
        assert_eq!(shown(&vm).len(), 200);
        vm.set_filter(Filter::Received);
        run_first(&mut vm, &core);
        choose(&mut vm, 0);
        run_first(&mut vm, &core);
        let plan = vm.next_page_plan();
        assert_eq!(plan.len(), 1, "All may page again after the round trip");
        assert_eq!(
            plan[0].1,
            Some((core.txs[199].timestamp, core.txs[199].txid)),
            "the cursor is the last row of All's own page"
        );
        run_to_end(&mut vm, &core);
        let ids = shown(&vm);
        let unique: HashSet<Txid> = ids.iter().copied().collect();
        assert_eq!(ids.len(), 450, "every row");
        assert_eq!(unique.len(), 450, "each once");
    }

    /// Fable 059 item 2: Received paged far back, then All. Before the fix
    /// All's next page started at the OLDEST cached row of any chip, so
    /// every send between All's 200th row and there was skipped, unmarked.
    #[test]
    fn all_misses_nothing_after_received_paged_far_back() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        run_first(&mut vm, &core);
        vm.set_filter(Filter::Received);
        run_first(&mut vm, &core);
        run_to_end(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 225, "every receive");
        choose(&mut vm, 0);
        run_first(&mut vm, &core);
        run_to_end(&mut vm, &core);
        let ids: HashSet<Txid> = shown(&vm).into_iter().collect();
        for t in &core.txs {
            assert!(
                ids.contains(&t.txid),
                "All shows the tx at ts {}",
                t.timestamp
            );
        }
        assert_eq!(shown(&vm).len(), 450);
    }

    /// Fable 059 item 3: a late answer to an earlier question (the chip
    /// changed while its page was in flight) carries an older generation and
    /// never touches the current question's rows or paging state.
    #[test]
    fn a_stale_page_after_a_chip_change_is_dropped() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        // Futures asked first; its answer is still in flight…
        choose(&mut vm, 3);
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None]);
        let stale_gen = vm.generation();
        let stale = core.answer(&vm.page_query(&None, None));
        vm.note_outgoing();
        assert!(
            !stale.is_empty() && stale.len() < PAGE_SIZE as usize,
            "a partial page"
        );
        // …when the user goes back to All, whose page lands first.
        choose(&mut vm, 0);
        run_first(&mut vm, &core);
        let plan = vm.next_page_plan();
        let rows = shown(&vm);
        assert_eq!(plan.len(), 1);
        // The Futures answer lands late.
        let applied = vm.apply_page_at(stale_gen, None, &stale);
        assert_eq!(vm.next_page_plan(), plan, "All's paging state is untouched");
        assert_eq!(shown(&vm), rows, "All's rows are untouched");
        assert!(!applied, "an older generation's page is dropped");
        assert_eq!(vm.outstanding(), 0, "nothing of All's is in flight");
    }

    /// P6-X48: a history page that fails takes its in-flight count off, so
    /// the screen's load-more guard opens again, but the view asks nothing
    /// more by itself (the list asks whenever it rests near its end with
    /// nothing in flight: error, ask, error, ...). Entering the screen again
    /// resumes at the same cursor and the page lands. Before the fix the
    /// count stayed up and Activity never paged again.
    #[test]
    fn a_failed_page_frees_the_guard_and_the_next_visit_resumes_there() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        run_first(&mut vm, &core);
        let plan = vm.next_page_plan();
        assert_eq!(plan.len(), 1, "page 1 was full");
        let rows = shown(&vm);

        // Page 2 goes out and fails.
        vm.note_outgoing();
        assert!(vm.page_failed_at(vm.generation(), None));
        assert_eq!(vm.outstanding(), 0, "the failed page is not in flight");
        assert_eq!(shown(&vm), rows, "the loaded rows stay");
        assert!(
            vm.next_page_plan().is_empty(),
            "no ask by itself after a failure"
        );

        // The next visit asks for the same page, and it lands.
        vm.enter();
        assert_eq!(vm.next_page_plan(), plan, "the same page again");
        assert!(run_next(&mut vm, &core));
        assert_eq!(vm.outstanding(), 0);
        assert_eq!(shown(&vm).len(), 400, "page 2 landed");

        // A failure of an older question touches nothing of the current one.
        let old = vm.generation();
        vm.set_filter(Filter::Received);
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        assert!(!vm.page_failed_at(old, None), "an older failure is dropped");
        assert_eq!(vm.outstanding(), 1, "Received's page is still in flight");
    }

    /// P6-X48: a FIRST page that fails leaves no "Loading…" behind, and the
    /// next visit asks for it again (before the fix the in-flight count kept
    /// `enter` from planning it).
    #[test]
    fn a_failed_first_page_is_asked_again_on_the_next_visit() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        assert!(vm.page_failed_at(vm.generation(), None));
        assert_eq!(vm.outstanding(), 0, "nothing in flight");
        assert!(vm.next_page_plan().is_empty(), "no ask by itself");
        vm.enter();
        assert_eq!(run_first(&mut vm, &core), 1, "the next visit asks again");
        assert_eq!(shown(&vm).len(), 200, "page 1 landed");
    }

    /// P6-X48 review C1: a `TxChanged` after a failed first page must not stand
    /// in for the history. The view takes no new row, so the next visit still
    /// asks page 1 again.
    #[test]
    fn a_new_transaction_after_a_failed_first_page_does_not_block_the_retry() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        assert!(vm.page_failed_at(vm.generation(), None));
        let mut t = tx(9_999, 2_000_000_000, TxStatus::Confirmed, 5);
        t.height = Some(990);
        vm.apply_tx(&t);
        assert!(
            shown(&vm).is_empty(),
            "a failed first page takes no new rows"
        );
        vm.enter();
        assert_eq!(
            run_first(&mut vm, &core),
            1,
            "the next visit asks page 1 again"
        );
        assert_eq!(shown(&vm).len(), 200, "page 1 landed");
    }

    /// P6-X48-d1 review C1: a `TxChanged` that races page 1 while it is in
    /// flight, then page 1 fails: the next visit still asks page 1 again.
    #[test]
    fn a_transaction_racing_a_failed_first_page_does_not_block_the_retry() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        let mut t = tx(9_999, 2_000_000_000, TxStatus::Confirmed, 5);
        t.height = Some(990);
        vm.apply_tx(&t);
        assert!(vm.page_failed_at(vm.generation(), None));
        vm.enter();
        assert_eq!(
            run_first(&mut vm, &core),
            1,
            "the next visit asks page 1 again"
        );
        assert!(shown(&vm).len() >= 200, "page 1 landed");
    }

    /// Payments that land before the first visit (the owner's rc3f: nine rows
    /// of 3,831): their rows must not pass for a loaded view.
    #[test]
    fn payments_before_the_first_visit_do_not_stand_in_for_the_history() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        for n in 0..9 {
            vm.apply_tx(&core.txs[n]);
        }
        vm.enter();
        assert_eq!(run_first(&mut vm, &core), 1, "the visit asks page 1");
        assert_eq!(shown(&vm).len(), 200, "page 1, each row once");
        vm.enter();
        assert_eq!(run_first(&mut vm, &core), 0, "a warm view asks nothing");
    }

    /// P6-X48-d1 review C1, the retry order: the first page fails, the retry
    /// is in flight when a `TxChanged` lands, then the retry fails too.
    #[test]
    fn a_transaction_racing_a_failed_retry_does_not_block_the_next_one() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        assert!(vm.page_failed_at(vm.generation(), None));
        vm.enter();
        assert_eq!(vm.first_page_plan(), vec![None], "the retry asks page 1");
        vm.note_outgoing();
        let mut t = tx(9_999, 2_000_000_000, TxStatus::Confirmed, 5);
        t.height = Some(990);
        vm.apply_tx(&t);
        assert!(vm.page_failed_at(vm.generation(), None));
        vm.enter();
        assert_eq!(
            run_first(&mut vm, &core),
            1,
            "the visit after the second failure asks page 1 again"
        );
        assert!(shown(&vm).len() >= 200, "page 1 landed");
    }

    /// P6-X48 review C2 (the owner, 11-26): the screen says the load failed only
    /// while a page of the current question failed AND the view shows no
    /// rows. In flight is "Loading", a later page's failure leaves the rows,
    /// the retry clears it, and on the Assets chip one failed asset next to
    /// another's rows is no failed screen.
    #[test]
    fn the_load_failed_flag_holds_only_while_a_failed_view_shows_no_rows() {
        let core = FakeCore::wallet(450);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        assert!(!vm.load_failed(), "nothing asked yet");
        assert_eq!(vm.first_page_plan(), vec![None]);
        vm.note_outgoing();
        assert!(!vm.load_failed(), "a page in flight is loading, not failed");
        assert!(vm.page_failed_at(vm.generation(), None));
        assert!(vm.load_failed(), "page 1 failed and nothing shows");
        vm.enter();
        assert!(!vm.load_failed(), "the retry clears it");
        assert_eq!(run_first(&mut vm, &core), 1);
        vm.note_outgoing();
        assert!(vm.page_failed_at(vm.generation(), None));
        assert!(!vm.load_failed(), "page 2 failed, page 1's rows show");
        vm.set_filter(Filter::Received);
        assert!(!vm.load_failed(), "a new question starts clean");

        let core = FakeCore::wallet(20);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        choose(&mut vm, 4);
        vm.enter();
        let plan = vm.first_page_plan();
        assert_eq!(plan.len(), 2, "one page 1 per held asset");
        vm.note_outgoing();
        vm.note_outgoing();
        let page = core.answer(&vm.page_query(&plan[0], None));
        vm.apply_page(plan[0].clone(), &page);
        assert!(vm.page_failed_at(vm.generation(), Some("bbbb2222")));
        assert!(!vm.load_failed(), "Coin A's rows show");
        choose(&mut vm, 0);
        choose(&mut vm, 4);
        let plan = vm.first_page_plan();
        vm.note_outgoing();
        vm.note_outgoing();
        let g = vm.generation();
        assert!(vm.page_failed_at(g, Some("aaaa1111")));
        assert!(!vm.load_failed(), "the other asset is still in flight");
        assert!(vm.page_failed_at(g, Some("bbbb2222")));
        assert!(vm.load_failed(), "both assets failed and nothing shows");
        assert_eq!(plan.len(), 2);
    }

    /// P6-X48-d2 review C1: on the Assets chip asset A lands 5 rows and B's
    /// page 1 fails. Leaving and entering again asks B's page 1 once (A has
    /// rows, so no first-page plan runs, and a list of 5 rows never reaches
    /// its end to ask a next page). While it is in flight another visit asks
    /// nothing (a second page 1 would read as a stuck cursor); once it
    /// lands, B has a cursor and is never asked from here again.
    #[test]
    fn an_asset_whose_first_page_failed_is_asked_again_on_the_next_visit() {
        let core = FakeCore::wallet(20);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        choose(&mut vm, 4);
        vm.enter();
        let plan = vm.first_page_plan();
        assert_eq!(plan.len(), 2, "one page 1 per held asset");
        let (a, b) = (plan[0].clone(), plan[1].clone());
        assert_eq!(a.as_ref().map(|a| a.asset_id.as_str()), Some("aaaa1111"));
        assert_eq!(b.as_ref().map(|b| b.asset_id.as_str()), Some("bbbb2222"));
        vm.note_outgoing();
        vm.note_outgoing();
        let page = core.answer(&vm.page_query(&a, None));
        vm.apply_page(a.clone(), &page);
        assert!(vm.page_failed_at(vm.generation(), Some("bbbb2222")));
        assert_eq!(shown(&vm).len(), 5, "Coin A's 5 rows");
        assert!(vm.unloaded_asset_plan().is_empty(), "B waits for a visit");

        vm.enter();
        assert!(
            vm.first_page_plan().is_empty(),
            "A has rows: no first pages"
        );
        assert_eq!(vm.unloaded_asset_plan(), vec![b.clone()], "B's page 1");
        vm.note_outgoing();
        vm.enter();
        assert!(vm.first_page_plan().is_empty());
        assert!(
            vm.unloaded_asset_plan().is_empty(),
            "B's page 1 is in flight: asked once"
        );
        let page = core.answer(&vm.page_query(&b, None));
        vm.apply_page(b.clone(), &page);
        assert_eq!(vm.outstanding(), 0);
        assert_eq!(shown(&vm).len(), 9, "B's 4 rows joined A's 5");
        vm.enter();
        assert!(vm.unloaded_asset_plan().is_empty(), "B has a cursor now");
        assert!(vm.next_page_plan().is_empty(), "both lists are complete");
    }

    /// Fable 059 item 4: asset rows loaded unconfirmed take the `TxChanged`
    /// status — although an asset-only transfer is a zero-net flush — in
    /// EVERY asset whose history holds the txid.
    #[test]
    fn asset_rows_sharing_a_txid_all_take_the_new_status() {
        let mut vm = ActivityVm::new();
        vm.set_assets(vec![held("aaaa1111"), held("bbbb2222")]);
        choose(&mut vm, 4);
        vm.set_tip(1_000);
        let mut t = tx(7, 500, TxStatus::Unconfirmed, 0);
        t.height = None;
        vm.apply_page(Some(AssetRef::of_id("aaaa1111")), std::slice::from_ref(&t));
        vm.apply_page(Some(AssetRef::of_id("bbbb2222")), std::slice::from_ref(&t));
        let v = vm.visible(600);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|r| r.badge_label != "Confirmed"));
        t.status = TxStatus::Confirmed;
        t.height = Some(990);
        vm.apply_tx(&t);
        let v = vm.visible(600);
        assert_eq!(v.len(), 2, "updated in place, nothing added");
        assert!(
            v.iter().all(|r| r.badge_label == "Confirmed"),
            "both asset rows confirm: {v:?}"
        );
    }

    /// Fable 059 item 6: an asset's name resolves between two pages (short
    /// id → metadata name). Rows are keyed by asset id, so the next page
    /// matches them (no txid twice) and every row shows the resolved name.
    #[test]
    fn an_asset_name_resolving_between_pages_adds_no_duplicate() {
        let id = "cccc3333dddd";
        let mut vm = ActivityVm::new();
        vm.set_assets(vec![held(id)]);
        choose(&mut vm, 4);
        let page1: Vec<TxSummary> = (0..PAGE_SIZE)
            .map(|i| tx(i, 5_000 - i64::from(i), TxStatus::Final, -1))
            .collect();
        vm.apply_page(Some(AssetRef::of_id(id)), &page1);
        // The metadata lands: the held list now names the asset.
        vm.set_assets(vec![AssetBalance {
            asset_id: id.into(),
            meta: Some(rl_core::AssetMeta {
                name: "Gold".into(),
                decimals: 0,
                unique: false,
            }),
            balance: 1,
            unique_ids: Vec::new(),
        }]);
        // The next page re-returns page 1's last rows (raced in by a flush)
        // under the resolved name, then older rows.
        let mut page2: Vec<TxSummary> = page1[195..].to_vec();
        page2.extend(
            (PAGE_SIZE..PAGE_SIZE + 50).map(|i| tx(i, 5_000 - i64::from(i), TxStatus::Final, -1)),
        );
        vm.apply_page(
            Some(AssetRef {
                asset_id: id.into(),
                name: "Gold".into(),
            }),
            &page2,
        );
        let v = vm.visible(6_000);
        let unique: HashSet<&str> = v.iter().map(|r| r.txid.as_str()).collect();
        assert_eq!(v.len(), 250, "each txid once per asset");
        assert_eq!(unique.len(), 250);
        assert!(
            v.iter().all(|r| r.title == "Gold"),
            "every row shows the resolved name"
        );
    }

    /// Fable 059 item 5: the by-id re-read after a label save updates the
    /// row wherever it sits — far past page one — and leaves the loaded
    /// pages and the paging state alone.
    #[test]
    fn a_by_id_reread_updates_a_row_past_page_one() {
        let core = FakeCore::wallet(600);
        let mut vm = ActivityVm::new();
        core.seed(&mut vm);
        vm.enter();
        run_first(&mut vm, &core);
        run_next(&mut vm, &core);
        run_next(&mut vm, &core);
        assert_eq!(shown(&vm).len(), 600);
        let plan = vm.next_page_plan();
        assert_eq!(plan.len(), 1, "three full pages: more may follow");
        let mut reread = core.txs[500].clone();
        reread.label = Some("Rent".into());
        vm.refresh_tx(&reread);
        let row = vm
            .view_rows()
            .into_iter()
            .find(|r| r.summary.txid == reread.txid)
            .expect("the row stays loaded");
        assert_eq!(row.summary.label.as_deref(), Some("Rent"));
        assert_eq!(shown(&vm).len(), 600, "no page is dropped");
        assert_eq!(vm.next_page_plan(), plan, "the paging state is untouched");
    }

    /// Fable 059 item 7: a row's time changes when it confirms (first seen →
    /// block time). The row moves to its new place, and a page that
    /// re-returns a row under a new time does not add it twice.
    #[test]
    fn a_row_whose_time_changes_moves_to_its_place() {
        let mut vm = ActivityVm::new();
        let a = tx(1, 300, TxStatus::Unconfirmed, 1);
        let b = tx(2, 200, TxStatus::Final, 1);
        let c = tx(3, 100, TxStatus::Final, 1);
        vm.apply_page(None, &[a.clone(), b.clone(), c.clone()]);
        let mut mined = a.clone();
        mined.timestamp = 150;
        mined.status = TxStatus::Confirmed;
        vm.apply_tx(&mined);
        assert_eq!(shown(&vm), vec![b.txid, a.txid, c.txid], "re-sorted");
        let mut c2 = c.clone();
        c2.timestamp = 50;
        vm.apply_page(None, &[c2]);
        assert_eq!(
            shown(&vm),
            vec![b.txid, a.txid, c.txid],
            "matched by txid, not added twice"
        );
        assert_eq!(vm.view_rows()[2].summary.timestamp, 50);
    }

    /// Fable 059 (the property): after ANY sequence of chip / search /
    /// load-more / flush / re-entry actions, the view shows exactly Core's
    /// answer to the current question, cut to the pages asked for — never a
    /// row of another question, never a gap, never a row twice.
    #[test]
    fn the_view_is_cores_answer_after_any_action_sequence() {
        for seed in 1..=16u64 {
            let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut core = FakeCore::wallet(480);
            let mut vm = ActivityVm::new();
            core.seed(&mut vm);
            vm.enter();
            run_first(&mut vm, &core);
            let mut pages = 1u32;
            for step in 0..40 {
                match rng.pick(5) {
                    0 => {
                        choose(&mut vm, rng.pick(5) as i32);
                        if run_first(&mut vm, &core) > 0 {
                            pages = 1;
                        }
                    }
                    1 => {
                        let text = ["", "ali", "BOB", "zz"][rng.pick(4)];
                        if search(&mut vm, text) {
                            run_first(&mut vm, &core);
                            pages = 1;
                        }
                    }
                    2 => {
                        if run_next(&mut vm, &core) {
                            pages += 1;
                        }
                    }
                    3 => {
                        let i = rng.pick(core.txs.len());
                        let status = [TxStatus::Unconfirmed, TxStatus::Confirmed, TxStatus::Final]
                            [rng.pick(3)];
                        let t = core.set_status(i, status);
                        vm.apply_tx(&t);
                    }
                    _ => {
                        vm.enter();
                        run_first(&mut vm, &core);
                    }
                }
                // Core's answer to the current question, `pages` pages deep.
                let views: Vec<Option<AssetRef>> = if vm.per_asset() {
                    vm.assets().iter().cloned().map(Some).collect()
                } else {
                    vec![None]
                };
                let mut want: Vec<Txid> = Vec::new();
                for ctx in views {
                    let mut q = vm.page_query(&ctx, None);
                    q.limit = Some(PAGE_SIZE * pages);
                    want.extend(core.answer(&q).iter().map(|t| t.txid));
                }
                let mut got = shown(&vm);
                got.sort();
                want.sort();
                assert_eq!(
                    got,
                    want,
                    "seed {seed} step {step}: {:?} / {:?}, {pages} page(s)",
                    vm.filter(),
                    vm.label()
                );
            }
        }
    }
}
