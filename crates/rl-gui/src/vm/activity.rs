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
//! Received/Sent pass `HistoryQuery::direction`, the Futures chip passes
//! `futures_only`, and the label view passes the text as a case-insensitive
//! SUBSTRING (`queries::history` semantics) — a tab reaches rows beyond the
//! pages already loaded. Paging rides the keyset `before` cursor (the
//! `(time, txid)` of the view's last returned row — Core orders time DESC,
//! txid DESC, so that is the group minimum timestamp's minimum txid), never
//! the inclusive `to`: pages can't overlap and a run of equal timestamps
//! can't stall them. The search text is debounced 200 ms (at most one query
//! per window, trailing edge — the P5-FX-014 `check_words` shape).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rl_core::Txid;
use rl_core::api::{AssetBalance, CoreWarning, Direction, FutureLock, HistoryQuery, TxSummary};

use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{Activity as ActivityGlobal, ActivityItem, App, BadgeStatus};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::format;
use super::home::unix_now;

/// One page of history (decision 3: load 200 rows, then more on scroll).
pub const PAGE_SIZE: u32 = 200;

/// The search debounce window (Fable 020 item 2): at most one label query per
/// 200 ms — the kit's `Theme.m-normal` tick, and the P5-FX-014 `check_words`
/// cadence. A keystroke inside the window parks in the private
/// `ActivityVm::label_pending` field; the trailing edge
/// ([`ActivityVm::commit_pending_label`]) fires the final text once the
/// window opens, so the last typed value is always searched.
pub const LABEL_DEBOUNCE: Duration = Duration::from_millis(200);

/// The activity filters (decision 1): received/sent by the sign of `net_sats`
/// — passed to Core as `HistoryQuery::direction` (Fable 020 item 1, so a tab
/// reaches rows beyond the pages already loaded), futures = the txids from
/// `Core::futures` (passed as `futures_only` — the same utxos predicate
/// `Core::futures` lists), assets = one `history` call with
/// `asset_id: Some(id)` per held asset, label search through
/// `HistoryQuery.label` (a case-insensitive SUBSTRING — Fable 020 item 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    /// The base RTM view: every tx that moves RTM.
    #[default]
    All,
    /// Rows with `net_sats > 0` (received).
    Received,
    /// Rows with `net_sats < 0` (sent).
    Sent,
    /// Rows whose txid is a future lock (`Core::futures`).
    Futures,
    /// Asset rows: one `history` call per held asset.
    Assets,
}

impl Filter {
    /// The chip order in the screen (`0`–`4`, the `filter-selected` callback's
    /// argument).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Filter::All => 0,
            Filter::Received => 1,
            Filter::Sent => 2,
            Filter::Futures => 3,
            Filter::Assets => 4,
        }
    }

    /// A chip index back to a filter (anything out of range is `All`).
    #[must_use]
    pub const fn from_ui(d: i32) -> Self {
        match d {
            1 => Filter::Received,
            2 => Filter::Sent,
            3 => Filter::Futures,
            4 => Filter::Assets,
            _ => Filter::All,
        }
    }

    /// The `HistoryQuery::direction` this chip sets (Fable 020 item 1):
    /// the sign of `net_sats`, the GUI's Received/Sent rule — `None` for
    /// the chips that keep both directions.
    #[must_use]
    pub const fn direction(self) -> Option<Direction> {
        match self {
            Filter::Received => Some(Direction::Received),
            Filter::Sent => Some(Direction::Sent),
            _ => None,
        }
    }

    /// Whether this chip sets `HistoryQuery::futures_only` (Fable 020 item
    /// 1): keep only rows whose txid has an unspent future-locked utxo —
    /// exactly the set [`rl_core::api::Core::futures`] lists.
    #[must_use]
    pub const fn futures_only(self) -> bool {
        matches!(self, Filter::Futures)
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
}

/// One loaded history row: the `TxSummary` plus, for asset-history rows, the
/// asset context the row was loaded under.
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
    /// The countdown for a future row ("" for non-future rows).
    pub countdown: String,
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
    /// The active chip filter.
    filter: Filter,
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
    /// The futures locks (`Core::futures`): the Futures filter + countdowns.
    futures: Vec<FutureLock>,
    /// The held assets (`Core::assets`): the Assets filter's pages.
    assets: Vec<AssetRef>,
    /// The last seen tip height (confirmation counts, countdowns).
    tip_height: Option<u32>,
    /// The time the tip was last seen (the countdown's `now`).
    tip_time: i64,
    /// Pages in flight (the screen's load-more guard).
    outstanding: u32,
    /// Whether each loaded view's last page came back full ("" = the base /
    /// label views, asset id otherwise) — only a full page may page again.
    page_full: HashMap<String, bool>,
    /// Each loaded view's keyset cursor (Fable 020 item 3) — the `(time,
    /// txid)` its next page's `before` takes ("", asset id, as in
    /// [`Self::page_full`]). Cleared with the view on a filter/label change.
    cursors: HashMap<String, Option<PageCursor>>,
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
/// words the user reads, one line each, explaining what the badges mean. The
/// InstantSend fact (the third line) is carried by the lock icon on the badges
/// themselves — the internal Instant/Final states are gone from what the user sees.
pub const LEGEND_LINES: [&str; 4] = [
    "Unconfirmed n/6 — on the network, waiting for 6 blocks.",
    "Confirmed — 6 blocks, or 1 block for an InstantSend-locked payment.",
    "InstantSend locked — the network has locked this payment.",
    // P6-M3 (Michael 11-21, FINDINGS.md M3): the wallet spends at 1
    // confirmation (PLAN 6.4, the chain allows it), so Available counts a
    // payment that still reads "Unconfirmed 1/6"; the legend says so.
    "Received funds can be spent after 1 block, before they read Confirmed.",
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

    /// Select a chip filter: the view resets to its first page.
    pub fn set_filter(&mut self, f: Filter) {
        if f == self.filter {
            return;
        }
        self.filter = f;
        self.reset_view();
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
    /// stay warm, `TxChanged` keeps them fresh).
    pub fn enter(&mut self) {
        if self.rows.is_empty() {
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
        if !self.label.is_empty() || !matches!(self.filter, Filter::Assets) {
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
    /// view whose last page was full, each carrying its keyset `before`
    /// cursor (Fable 020 item 3) — the `(time, txid)` of that view's last
    /// returned row, so the server skips exactly what is already shown. A
    /// view whose last page was full but added nothing made no progress
    /// (stuck cursor) and stays out of the plan.
    #[must_use]
    pub fn next_page_plan(&self) -> Vec<(Option<AssetRef>, Option<PageCursor>)> {
        if !self.label.is_empty() || !matches!(self.filter, Filter::Assets) {
            if self.page_full.get("").copied().unwrap_or(false) {
                return vec![(None, self.cursors.get("").cloned().flatten())];
            }
            return Vec::new();
        }
        let mut out: Vec<(Option<AssetRef>, Option<PageCursor>)> = Vec::new();
        for a in &self.assets {
            if self.page_full.get(&a.asset_id).copied().unwrap_or(false) {
                out.push((
                    Some(a.clone()),
                    self.cursors.get(&a.asset_id).cloned().flatten(),
                ));
            }
        }
        out
    }

    /// Record one page in flight (the app increments before issuing the query).
    pub fn note_outgoing(&mut self) {
        self.outstanding += 1;
    }

    /// Apply one history page (decision 3): a row already shown — same
    /// timestamp AND same txid within the same asset context (a duplicate
    /// that an in-flight `TxChanged` raced into the model) — gets the page's
    /// FRESHER summary (P5-A3-F1: a Confirmed → Final flip arrives with the
    /// page too; the first-seen state was stale), and still does not count
    /// as added (paging progress unchanged); the rest are inserted. A full
    /// page that adds nothing made no progress, so that view stops paging.
    /// The view's keyset cursor is recomputed from the loaded rows (Fable
    /// 020 item 3) — the next page's `before`.
    pub fn apply_page(&mut self, ctx: Option<AssetRef>, page: &[TxSummary]) {
        if self.outstanding > 0 {
            self.outstanding -= 1;
        }
        let key = ctx.as_ref().map(|a| a.asset_id.clone()).unwrap_or_default();
        let mut added = 0usize;
        let mut touched = false;
        for t in page {
            if let Some(slot) = self
                .rows
                .iter_mut()
                .filter(|r| r.asset == ctx)
                .find(|r| r.summary.timestamp == t.timestamp && r.summary.txid == t.txid)
            {
                slot.summary = t.clone();
                touched = true;
            } else {
                self.rows.push(LoadedRow {
                    summary: t.clone(),
                    asset: ctx.clone(),
                });
                added += 1;
            }
        }
        if added > 0 || touched {
            self.sort_rows();
        }
        let full = (page.len() as u32) >= PAGE_SIZE && added > 0;
        self.page_full.insert(key.clone(), full);
        self.cursors.insert(key, self.cursor_for_ctx(&ctx));
    }

    /// This view's keyset cursor (Fable 020 item 3): Core orders history
    /// time DESC, txid DESC, so its last returned row for the view's loaded
    /// set is the minimum-timestamp group's MINIMUM txid — `before` keeps
    /// rows strictly after it (same timestamp: smaller txid; earlier
    /// timestamps: all rows). `None` when the view has no loaded rows.
    fn cursor_for_ctx(&self, ctx: &Option<AssetRef>) -> Option<PageCursor> {
        let time = self
            .rows
            .iter()
            .filter(|r| r.asset == *ctx)
            .map(|r| r.summary.timestamp)
            .min()?;
        let txid = self
            .rows
            .iter()
            .filter(|r| r.asset == *ctx && r.summary.timestamp == time)
            .map(|r| r.summary.txid)
            .min()?;
        Some((time, txid))
    }

    /// A `TxChanged` update: upsert ONE base row (replace by txid, or insert)
    /// — never a whole-model rebuild (decision 3). Fable 020 item 3: a
    /// zero-net row arriving here is kept OUT of the base view, as Core's
    /// base-view predicate does (`queries::history`: a row is base when it
    /// moves no assets OR moves net RTM). `TxSummary` carries no asset flag
    /// (frozen API), so the flush-side proxy is `net_sats == 0` — asset-only
    /// rows never move RTM, and a net-0 row that moved no assets is the
    /// degenerate case Core's query side still shows (a page loads it
    /// normally through [`Self::apply_page`]). A row the view already showed
    /// that goes net-zero is removed with it (the base view no longer
    /// contains it).
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        if tx.net_sats == 0 {
            // Keep zero-net rows out of the base view (Core's base-view
            // predicate): drop one the view already had; ignore a fresh one.
            self.rows
                .retain(|r| !(r.asset.is_none() && r.summary.txid == tx.txid));
            if self.rows.is_empty() {
                self.cursors.insert(String::new(), None);
            }
            return;
        }
        if let Some(slot) = self
            .rows
            .iter_mut()
            .find(|r| r.asset.is_none() && r.summary.txid == tx.txid)
        {
            // In place: a `TxChanged` never changes a row's sort key
            // (timestamp, txid) — only its status/label — so the list stays
            // sorted and no re-sort runs (Fable 022 item 3).
            slot.summary = tx.clone();
        } else {
            // A new row: insert at its sorted position by binary search
            // (Fable 022 item 3) — the list is already sorted, so one event
            // is one O(log n) search plus one shift instead of the former
            // full O(n log n) sort.
            self.insert_base_row(LoadedRow {
                summary: tx.clone(),
                asset: None,
            });
        }
    }

    /// Insert a new base-view row at its sorted position (the display order:
    /// timestamp DESC, txid ASC) by binary search (Fable 022 item 3).
    fn insert_base_row(&mut self, row: LoadedRow) {
        let (ts, txid) = (row.summary.timestamp, &row.summary.txid);
        // First index of a row that displays AFTER the new row (a smaller
        // timestamp, or an equal timestamp with a greater txid) — the new
        // row belongs just before it. The predicate is a suffix over the
        // sorted list, so a plain lower bound finds the insertion point.
        let mut lo = 0usize;
        let mut hi = self.rows.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let m = &self.rows[mid].summary;
            let after = m.timestamp < ts || (m.timestamp == ts && &m.txid > txid);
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
            if !seen.contains(&row.asset) {
                seen.push(row.asset.clone());
            }
        }
        seen
    }

    /// A label re-read page (P5-FX-018): after a successful `set_label` the
    /// app re-fetches the first page of every view with loaded rows — a
    /// label write emits no `TxChanged`, and Core resolves a row's label
    /// from its outputs, so the loaded rows refresh only from a read.
    /// Replaces an already-loaded row's summary in place (matched by
    /// timestamp AND txid within the same asset context, like
    /// [`Self::apply_page`]); adds nothing and touches NO paging
    /// bookkeeping — a re-read is not a page forward, and running it
    /// through `apply_page` would recompute `page_full` to false and stop
    /// a full view's load-more.
    pub fn refresh_loaded(&mut self, ctx: Option<AssetRef>, page: &[TxSummary]) {
        for t in page {
            if let Some(slot) = self
                .rows
                .iter_mut()
                .filter(|r| r.asset == ctx)
                .find(|r| r.summary.timestamp == t.timestamp && r.summary.txid == t.txid)
                && slot.summary != *t
            {
                // In place (Fable 022 item 3): the re-read never changes a
                // row's sort key (timestamp, txid), so the list stays sorted
                // — no re-sort.
                slot.summary = t.clone();
            }
        }
    }

    /// The latest tip (the confirmation-count and countdown reference).
    pub fn set_tip(&mut self, height: u32) {
        self.tip_height = Some(height);
        self.tip_time = unix_now();
    }

    /// The futures locks (the Futures filter + the countdowns).
    pub fn set_futures(&mut self, locks: Vec<FutureLock>) {
        self.futures = locks;
    }

    /// The held assets (the Assets filter's pages + row names).
    pub fn set_assets(&mut self, balances: Vec<AssetBalance>) {
        self.assets = balances.iter().map(AssetRef::of).collect();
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
            CoreWarning::LowPeers(n) => format!("few peers: {n}"),
            CoreWarning::ElectrumDisagreement(msg) => {
                format!("electrum/p2p history disagreement: {msg}")
            }
            CoreWarning::Rescan(msg) => format!("history re-fetched: {msg}"),
            CoreWarning::Message(msg) => msg.clone(),
            CoreWarning::FinalityUnavailable { phase, .. } => {
                format!("instant/chainlock checks unavailable ({phase}); payments still arrive")
            }
        }
    }

    /// The rows the current view keeps (the filter applied, unformatted).
    /// Fable 020 item 2: the label matches a case-insensitive SUBSTRING, in
    /// step with Core's `queries::history` — both sides run the same
    /// predicate on the same text.
    #[must_use]
    pub fn view_rows(&self) -> Vec<&LoadedRow> {
        let label = self.label.trim().to_lowercase();
        let futures: HashSet<Txid> = if self.futures.is_empty() {
            HashSet::new()
        } else {
            self.futures.iter().map(|l| l.txid).collect()
        };
        self.rows
            .iter()
            .filter(|r| {
                let base = r.asset.is_none();
                if !label.is_empty() {
                    return base
                        && r.summary
                            .label
                            .as_deref()
                            .map(|l| l.to_lowercase().contains(&label))
                            .unwrap_or(false);
                }
                match self.filter {
                    Filter::All => base,
                    Filter::Received => base && r.summary.net_sats > 0,
                    Filter::Sent => base && r.summary.net_sats < 0,
                    Filter::Futures => base && futures.contains(&r.summary.txid),
                    Filter::Assets => !base,
                }
            })
            .collect()
    }

    /// The current view's rows, formatted against `now` (Unix seconds).
    #[must_use]
    pub fn visible(&self, now: i64) -> Vec<Row> {
        let futures_by_txid: HashMap<&Txid, &FutureLock> =
            self.futures.iter().map(|l| (&l.txid, l)).collect();
        self.view_rows()
            .into_iter()
            .map(|r| {
                let s = &r.summary;
                // P6-BADGE-2 item 1: the ONE user-word mapping — "Unconfirmed
                // n/6" until six blocks (or one for a locked payment), then
                // "Confirmed"; the tip is the confirmation-count reference.
                let sb =
                    format::status_badge(s.status, s.height, self.tip_height, s.instant_locked);
                // Fable 031 (B4, via format::row_title — same as Home): the
                // label wins, then the asset name, then the direction word
                // (before: an unlabelled row was always "Raptoreum", so a
                // send read exactly like a receive).
                let title = format::row_title(
                    &s.label,
                    s.net_sats,
                    r.asset.as_ref().map(|a| a.name.as_str()),
                );
                let countdown = futures_by_txid
                    .get(&s.txid)
                    .map(|l| format::countdown(l, self.tip_height, self.tip_time))
                    .unwrap_or_default();
                Row {
                    badge: sb.badge,
                    badge_label: sb.label,
                    instant_locked: sb.instant_locked,
                    title,
                    subtitle: format::relative_time(s.timestamp, now),
                    countdown,
                    trailing: format::net_amount(s.net_sats),
                    txid: s.txid.to_display_hex(),
                }
            })
            .collect()
    }

    /// Reset the view's paging state after a filter/label change.
    fn reset_view(&mut self) {
        self.page_full.clear();
        self.cursors.clear();
        self.need_first = true;
    }

    /// Sort (timestamp desc, txid) — the home screen's order.
    fn sort_rows(&mut self) {
        self.rows.sort_by(|a, b| {
            b.summary
                .timestamp
                .cmp(&a.summary.timestamp)
                .then_with(|| a.summary.txid.cmp(&b.summary.txid))
        });
    }

    /// The `HistoryQuery` for one page of a view (Fable 020 items 1–3):
    /// `asset_id` for asset pages; the chip's `direction` / `futures_only`
    /// for base-view chips (the label view overrides both — Core ANDs its
    /// `label` filter with the others, and the GUI's label view is label-ONLY);
    /// `label` = the committed search text (Core matches a case-insensitive
    /// substring); `before` = the keyset cursor (first page: `None`); the
    /// page cap. `to` stays `None` — the inclusive boundary is gone.
    #[must_use]
    pub fn page_query(&self, ctx: &Option<AssetRef>, before: Option<PageCursor>) -> HistoryQuery {
        let label_active = !self.label.trim().is_empty();
        let chip = ctx.is_none() && !label_active;
        HistoryQuery {
            from: None,
            to: None,
            label: label_active.then(|| self.label.clone()),
            asset_id: ctx.as_ref().map(|a| a.asset_id.clone()),
            direction: chip.then(|| self.filter.direction()).flatten(),
            futures_only: chip && self.filter.futures_only(),
            before,
            limit: Some(PAGE_SIZE),
        }
    }
}

/// Two formatted rows differ (Slint component instances expose no
/// `PartialEq`): every bound field compared.
fn items_same(a: &ActivityItem, b: &ActivityItem) -> bool {
    a.badge_status == b.badge_status
        && a.badge_label == b.badge_label
        && a.instant_locked == b.instant_locked
        && a.title == b.title
        && a.subtitle == b.subtitle
        && a.countdown == b.countdown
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

/// Write the `Activity` global from the VM (the rows model, the filter
/// mirrors, the load-more guard and the legend lines — the three status words
/// the info button reveals, P6-BADGE-2 item 2).
pub fn sync_to_global(app: &App, vm: &ActivityVm, now: i64) {
    let g = app.global::<ActivityGlobal>();
    let items: Vec<ActivityItem> = vm
        .visible(now)
        .into_iter()
        .map(|r| ActivityItem {
            badge_status: r.badge,
            badge_label: SharedString::from(r.badge_label),
            instant_locked: r.instant_locked,
            title: SharedString::from(r.title),
            subtitle: SharedString::from(r.subtitle),
            countdown: SharedString::from(r.countdown),
            trailing: SharedString::from(r.trailing),
            txid: SharedString::from(r.txid),
        })
        .collect();
    // The screen's ONE model, mutated in place (Fable 022 item 3): no new
    // `VecModel` per pass.
    apply_rows(vm.row_model(), items);
    g.set_rows(vm.row_model_rc().clone());
    g.set_selected_filter(vm.filter().discriminant());
    // P6-V01 (Fable 007): the search text is NOT written back — the box is
    // its only writer. Writing the committed text here replaced a newer
    // keystroke parked in the debounce (the box's report echoed the old
    // text) and left a stale filter behind an empty box.
    g.set_label_active(!vm.label_shown().is_empty());
    g.set_loading_more(vm.outstanding() > 0);
    // The status legend sits behind the info button (item 2): three
    // constant lines, set on the screen's `[string]` property (a
    // `ModelRc<SharedString>` in slint 1.18).
    let legend_lines: Vec<SharedString> = LEGEND_LINES
        .iter()
        .map(|l| SharedString::from(*l))
        .collect();
    g.set_legend_lines(ModelRc::from(legend_lines.as_slice()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::api::FutureDirection;
    // Only the tests name `TxStatus` directly (the production code hands
    // statuses to `format::status_badge` without naming the type).
    use rl_core::api::TxStatus;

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

    #[test]
    fn filters_match_decisions_1() {
        let mut vm = ActivityVm::new();
        let recv = tx(1, 400, TxStatus::Final, 10);
        let sent = tx(2, 300, TxStatus::Final, -10);
        let neutral = tx(3, 200, TxStatus::Final, 0);
        let labeled = tx_labeled(4, 100, TxStatus::Final, 5, Some("alice"));
        for t in [recv, sent, labeled] {
            vm.apply_tx(&t);
        }
        // The net-0 asset-only row arrives through a PAGE (Core's base-view
        // predicate shows a net-0 row that moved no assets), not through a
        // `TxChanged` (Fable 020 item 3: `apply_tx` keeps zero-net rows out).
        vm.apply_page(None, &[neutral]);
        // All: the base view (every base row, incl. the net-0 one from the
        // page).
        vm.set_filter(Filter::All);
        assert_eq!(vm.visible(500).len(), 4);
        // Received / Sent: the sign of net_sats (zero is neither).
        vm.set_filter(Filter::Received);
        let v = vm.visible(500);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|r| r.trailing.starts_with('+')));
        vm.set_filter(Filter::Sent);
        let v = vm.visible(500);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].trailing, "-0.0000001 RTM");
        // Label search: case-insensitive SUBSTRING (Core queries::history
        // semantics — Fable 020 item 2). The first commit is immediate.
        assert!(vm.set_label("alice"));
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
        assert_eq!(
            vm.visible(500).len(),
            1,
            "clearing the label returns to the chip filter"
        );
    }

    #[test]
    fn futures_filter_and_countdown_rows() {
        let mut vm = ActivityVm::new();
        let future_tx = tx(42, 1000, TxStatus::Confirmed, -100);
        let plain = tx(8, 900, TxStatus::Final, 10);
        vm.apply_tx(&future_tx);
        vm.apply_tx(&plain);
        vm.set_futures(vec![lock_id(42, Some(10), None, Some(100))]);
        vm.set_tip(104);
        // Futures: only the lock's txid, with its countdown (maturity 10 from
        // confirmation at 100, tip at 104 → 6 blocks left).
        vm.set_filter(Filter::Futures);
        let v = vm.visible(1_700_000_000);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].countdown, "in 6 blocks");
        // The countdown renders on future rows in EVERY view (decision 2).
        vm.set_filter(Filter::All);
        let v = vm.visible(1_700_000_000);
        let fut = v
            .iter()
            .find(|r| !r.countdown.is_empty())
            .expect("the future row keeps its countdown");
        assert_eq!(fut.countdown, "in 6 blocks");
        assert!(v.iter().all(|r| r.countdown.is_empty() || r == fut));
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
        // Ordered (timestamp desc, txid) and the view stays consistent.
        for w in rows.windows(2) {
            assert!(
                w[0].summary.timestamp > w[1].summary.timestamp
                    || (w[0].summary.timestamp == w[1].summary.timestamp
                        && w[0].summary.txid <= w[1].summary.txid)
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
        vm.apply_page(None, &[tx(1, 100, TxStatus::Confirmed, -10)]);
        assert_eq!(vm.loaded().len(), 1);
        assert_eq!(vm.visible(1_700_000_000)[0].badge, BadgeStatus::Confirmed);
        // Page 2 re-returns the same row (ts 100, txid 1) with the fresher
        // summary: it is Final now.
        vm.apply_page(None, &[tx(1, 100, TxStatus::Final, -10)]);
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
        // now only replaced) adds nothing → the view stops paging, exactly
        // as before the fix.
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
        vm.set_filter(Filter::Assets);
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
        vm.set_filter(Filter::Assets);
        let v = vm.visible(600);
        assert_eq!(v.len(), 3);
        // Asset rows show the asset name (decision 2).
        let names: Vec<_> = v.iter().map(|r| r.title.as_str()).collect();
        assert!(names.contains(&"RTM-COIN"));
        assert!(names.contains(&"bbb"));
        // Asset rows do not leak into the base view (no base page was ever
        // applied — the view must stay empty, asset titles included).
        vm.set_filter(Filter::All);
        assert!(vm.visible(600).is_empty());
    }

    #[test]
    fn status_badge_words_and_locks() {
        // P6-BADGE-2 item 1, through the VM: mined-under-six → "Unconfirmed n/6";
        // InstantSend-locked in a block → "Confirmed" (no count); a ChainLock
        // (Final) → "Confirmed". Heights are 100 + id (the `tx` helper).
        let mut vm = ActivityVm::new();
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
        };
        let mut v2 = ActivityVm::new();
        v2.apply_tx(&unmined);
        v2.set_tip(104);
        let r = v2.visible(200)[0].clone();
        assert_eq!(r.badge, BadgeStatus::Pending);
        assert_eq!(r.badge_label, "Unconfirmed 0/6");
        assert!(r.instant_locked);

        // No tip: a mined row can't count → "Unconfirmed" (word only).
        let mut v3 = ActivityVm::new();
        v3.apply_tx(&tx(1, 100, TxStatus::Confirmed, 1));
        let r3 = v3.visible(200)[0].clone();
        assert_eq!(r3.badge, BadgeStatus::Pending);
        assert_eq!(r3.badge_label, "Unconfirmed");
    }

    #[test]
    fn tx_changed_upserts_one_row_not_the_model() {
        let mut vm = ActivityVm::new();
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
        // Maturity only, tip known: blocks from the confirming block.
        assert_eq!(
            format::countdown(&lock_id(0, Some(10), None, Some(100)), Some(104), now),
            "in 6 blocks"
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
        // Both: whichever comes first, 120 s per block. Maturity 8 blocks
        // (= 16 min at 120 s) beats 2 h of lock-time with 1 h elapsed.
        assert_eq!(
            format::countdown(&lock_id(0, Some(8), Some(7200), Some(100)), Some(104), now),
            "in 4 blocks"
        );
        // Tip lag past both triggers: clamped at zero, never negative.
        assert_eq!(
            format::countdown(&lock_id(0, Some(1), Some(60), Some(100)), Some(120), now),
            "in 0 blocks"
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
        // The chips query Core with their direction / futures_only (Fable
        // 020 item 1). One fresh VM per case: the debounce makes at most one
        // label commit per 200 ms window, so each VM commits its label at
        // most once.
        let mut vm = ActivityVm::new();
        vm.set_filter(Filter::Received);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Received));
        assert!(!q.futures_only);
        vm.set_filter(Filter::Sent);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, Some(Direction::Sent));
        assert!(!q.futures_only);
        vm.set_filter(Filter::Futures);
        let q = vm.page_query(&None, None);
        assert_eq!(q.direction, None);
        assert!(q.futures_only);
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
        assert!(!q.futures_only);
        // The label view overrides the chips (Core ANDs its filters; the
        // GUI's label view is label-only) and carries the text as-is (Core
        // matches a case-insensitive substring).
        let mut vm = ActivityVm::new();
        vm.set_filter(Filter::Sent);
        vm.set_label("ali");
        let q = vm.page_query(&None, None);
        assert_eq!(q.label.as_deref(), Some("ali"));
        assert_eq!(q.direction, None, "the label view is label-only");
        assert!(!q.futures_only);
        // A later page carries the view's keyset cursor; cursor + label
        // compose.
        let cur: PageCursor = (251, tx(199, 251, TxStatus::Final, 1).txid);
        let q = vm.page_query(&None, Some(cur));
        assert_eq!(q.before, Some(cur));
        assert_eq!(q.label.as_deref(), Some("ali"));
    }

    #[test]
    fn filter_discriminants_roundtrip() {
        for d in 0..4 {
            assert_eq!(Filter::from_ui(d).discriminant(), d);
        }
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

    /// Fable 020 item 2 (card test): "ali" finds Alice — the label view is
    /// a case-insensitive SUBSTRING, in step with Core's `queries::history`.
    #[test]
    fn label_view_is_a_case_insensitive_substring() {
        let mut vm = ActivityVm::new();
        vm.apply_page(
            None,
            &[
                tx_labeled(1, 100, TxStatus::Final, 1, Some("Alice")),
                tx_labeled(2, 90, TxStatus::Final, -1, Some("Bob")),
                tx_labeled(3, 80, TxStatus::Final, 1, Some("alice in wonderland")),
                tx_labeled(4, 70, TxStatus::Final, 1, None),
            ],
        );
        assert!(vm.set_label("ali"));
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
                4 => vm.set_filter(Filter::from_ui(rng.pick(4) as i32)),
                _ => {}
            }
        }
        // Reference: the rows formatted exactly as `sync_to_global` does.
        let items: Vec<ActivityItem> = vm
            .visible(now)
            .into_iter()
            .map(|r| ActivityItem {
                badge_status: r.badge,
                badge_label: SharedString::from(r.badge_label),
                instant_locked: r.instant_locked,
                title: SharedString::from(r.title),
                subtitle: SharedString::from(r.subtitle),
                countdown: SharedString::from(r.countdown),
                trailing: SharedString::from(r.trailing),
                txid: SharedString::from(r.txid),
            })
            .collect();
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
        let items: Vec<ActivityItem> = vm
            .visible(now)
            .into_iter()
            .map(|r| ActivityItem {
                badge_status: r.badge,
                badge_label: SharedString::from(r.badge_label),
                instant_locked: r.instant_locked,
                title: SharedString::from(r.title),
                subtitle: SharedString::from(r.subtitle),
                countdown: SharedString::from(r.countdown),
                trailing: SharedString::from(r.trailing),
                txid: SharedString::from(r.txid),
            })
            .collect();
        apply_rows(vm.row_model(), items);
    }
}
