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
//! (PLAN §4.7): the VM decides WHICH queries to issue ([`ActivityVm::first_page_plan`],
//! [`ActivityVm::next_page_plan`]); the app layer runs them on the command
//! thread and hands each page back through [`ActivityVm::apply_page`]
//! (decision 3: 200 rows, then more on scroll — `HistoryQuery` has no cursor,
//! so the next page passes `to` = the oldest loaded timestamp and this model
//! drops rows already shown).

use std::collections::{HashMap, HashSet};

use rl_core::Txid;
use rl_core::api::{AssetBalance, CoreWarning, FutureLock, HistoryQuery, TxStatus, TxSummary};

use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{Activity as ActivityGlobal, ActivityItem, App, BadgeStatus};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::format;
use super::home::{badge_of, unix_now};

/// One page of history (decision 3: load 200 rows, then more on scroll).
pub const PAGE_SIZE: u32 = 200;

/// The activity filters (decision 1): received/sent by the sign of `net_sats`,
/// futures = the txids from `Core::futures`, assets = one `history` call with
/// `asset_id: Some(id)` per held asset, label search through
/// `HistoryQuery.label` (exact match — Core `queries::history` semantics).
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
}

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
    /// The badge colour + word (`badge_of`; "Pending" maps from Unconfirmed).
    pub badge: BadgeStatus,
    /// The confirmation count for a `Confirmed` row ("3" → "Confirmed 3");
    /// empty for every other status.
    pub badge_label: String,
    /// The title: the label, or the asset name for asset rows, or "Raptoreum".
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
/// (timestamp desc, txid)), the active filter and label search, the futures
/// locks + held assets for the countdowns and the assets filter, the tip for
/// confirmation counts, and the first-sight explanation flags (PLAN §7.1).
#[derive(Default)]
pub struct ActivityVm {
    /// Every loaded row, sorted (timestamp desc, txid).
    rows: Vec<LoadedRow>,
    /// The active chip filter.
    filter: Filter,
    /// The label search text ("" = none; overrides the chips while non-empty).
    label: String,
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
    /// The screen needs its first page(s) for the current view (set on
    /// startup and every filter/label change).
    need_first: bool,
    /// The one-line explanations already shown (PLAN §7.1, `[instant, final]`).
    explained: [bool; 2],
}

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

    /// Select a chip filter: the view resets to its first page.
    pub fn set_filter(&mut self, f: Filter) {
        if f == self.filter {
            return;
        }
        self.filter = f;
        self.reset_view();
    }

    /// Set the label search ("" clears it back to the chip filter). The text
    /// is trimmed: `HistoryQuery.label` is an EXACT match in Core
    /// (`queries::history`), so both sides see the same string.
    pub fn set_label(&mut self, q: impl Into<String>) {
        let q = q.into().trim().to_owned();
        if q == self.label {
            return;
        }
        self.label = q;
        self.reset_view();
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
    /// view whose last page was full, `to` = that view's oldest loaded
    /// timestamp (inclusive — the duplicate rows are dropped in
    /// [`Self::apply_page`]).
    #[must_use]
    pub fn next_page_plan(&self) -> Vec<(Option<AssetRef>, Option<i64>)> {
        if !self.label.is_empty() || !matches!(self.filter, Filter::Assets) {
            if self.page_full.get("").copied().unwrap_or(false)
                && let Some(to) = self.view_oldest()
            {
                return vec![(None, Some(to))];
            }
            return Vec::new();
        }
        let mut out: Vec<(Option<AssetRef>, Option<i64>)> = Vec::new();
        for a in &self.assets {
            if self.page_full.get(&a.asset_id).copied().unwrap_or(false)
                && let Some(to) = self.asset_oldest(a)
            {
                out.push((Some(a.clone()), Some(to)));
            }
        }
        out
    }

    /// Record one page in flight (the app increments before issuing the query).
    pub fn note_outgoing(&mut self) {
        self.outstanding += 1;
    }

    /// Apply one history page (decision 3): a row already shown — same
    /// timestamp AND same txid within the same asset context (the `to`
    /// boundary is inclusive, so the overlap is expected) — gets the page's
    /// FRESHER summary (P5-A3-F1: a Confirmed → Final flip arrives with the
    /// page too; the first-seen state was stale), and still does not count
    /// as added (paging progress unchanged); the rest are inserted. A full
    /// page that adds nothing makes no progress, so that view stops paging.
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
        self.page_full.insert(key, full);
    }

    /// A `TxChanged` update: upsert ONE base row (replace by txid, or insert)
    /// — never a whole-model rebuild (decision 3).
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        if let Some(slot) = self
            .rows
            .iter_mut()
            .find(|r| r.asset.is_none() && r.summary.txid == tx.txid)
        {
            slot.summary = tx.clone();
        } else {
            self.rows.push(LoadedRow {
                summary: tx.clone(),
                asset: None,
            });
        }
        self.sort_rows();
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
        let mut touched = false;
        for t in page {
            if let Some(slot) = self
                .rows
                .iter_mut()
                .filter(|r| r.asset == ctx)
                .find(|r| r.summary.timestamp == t.timestamp && r.summary.txid == t.txid)
                && slot.summary != *t
            {
                slot.summary = t.clone();
                touched = true;
            }
        }
        if touched {
            self.sort_rows();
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
    #[must_use]
    pub fn view_rows(&self) -> Vec<&LoadedRow> {
        let label = self.label.trim();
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
                    return base && r.summary.label.as_deref() == Some(label);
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
                let badge = badge_of(s.status);
                let badge_label = if s.status == TxStatus::Confirmed {
                    Self::confirmations(s.height, self.tip_height)
                } else {
                    String::new()
                };
                let title = s
                    .label
                    .clone()
                    .or_else(|| r.asset.as_ref().map(|a| a.name.clone()))
                    .unwrap_or_else(|| "Raptoreum".to_owned());
                let countdown = futures_by_txid
                    .get(&s.txid)
                    .map(|l| format::countdown(l, self.tip_height, self.tip_time))
                    .unwrap_or_default();
                Row {
                    badge,
                    badge_label,
                    title,
                    subtitle: format::relative_time(s.timestamp, now),
                    countdown,
                    trailing: format::net_amount(s.net_sats),
                    txid: s.txid.to_display_hex(),
                }
            })
            .collect()
    }

    /// The one-line first-sight explanation (PLAN §7.1): the first visible
    /// Instant or Final row the user has not been explained yet yields its
    /// note exactly once; `None` when everything on screen is explained.
    pub fn take_note(&mut self, now: i64) -> Option<&'static str> {
        for r in self.visible(now) {
            match r.badge {
                BadgeStatus::Instant if !self.explained[0] => {
                    self.explained[0] = true;
                    return Some(format::INSTANT_NOTE);
                }
                BadgeStatus::Final if !self.explained[1] => {
                    self.explained[1] = true;
                    return Some(format::FINAL_NOTE);
                }
                _ => {}
            }
        }
        None
    }

    /// The confirmation count for a `Confirmed` row (Claude 11-10: the badge
    /// shows "Confirmed n"): `tip − height + 1`, empty when the count cannot
    /// be computed (no tip, or the tip sits below the row).
    #[must_use]
    pub fn confirmations(height: Option<u32>, tip: Option<u32>) -> String {
        match (height, tip) {
            (Some(h), Some(t)) if t >= h => (t - h + 1).to_string(),
            _ => String::new(),
        }
    }

    /// Reset the view's paging state after a filter/label change.
    fn reset_view(&mut self) {
        self.page_full.clear();
        self.need_first = true;
    }

    /// The oldest loaded timestamp in the current (base/label) view — the
    /// next page's `to`.
    fn view_oldest(&self) -> Option<i64> {
        self.view_rows()
            .into_iter()
            .map(|r| r.summary.timestamp)
            .min()
    }

    /// The oldest loaded timestamp of one asset's rows.
    fn asset_oldest(&self, a: &AssetRef) -> Option<i64> {
        self.rows
            .iter()
            .filter(|r| r.asset.as_ref() == Some(a))
            .map(|r| r.summary.timestamp)
            .min()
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
}

/// The history query for one page: `to` = the view's oldest timestamp (the
/// first page passes `None`), the label for label views, `asset_id` for asset
/// pages, and the page cap.
#[must_use]
pub fn query_for(ctx: &Option<AssetRef>, label: Option<&str>, to: Option<i64>) -> HistoryQuery {
    match ctx {
        Some(a) => HistoryQuery {
            from: None,
            to,
            label: None,
            asset_id: Some(a.asset_id.clone()),
            // P5-FX-020b wires these in; until then the chips stay
            // client-side and the query runs unfiltered on them.
            direction: None,
            futures_only: false,
            before: None,
            limit: Some(PAGE_SIZE),
        },
        None => HistoryQuery {
            from: None,
            to,
            label: label.map(str::to_owned),
            asset_id: None,
            direction: None,
            futures_only: false,
            before: None,
            limit: Some(PAGE_SIZE),
        },
    }
}

/// Write the `Activity` global from the VM (the rows model, the filter
/// mirrors, the load-more guard and the first-sight note).
pub fn sync_to_global(app: &App, vm: &ActivityVm, now: i64, note: Option<&str>) {
    let g = app.global::<ActivityGlobal>();
    let items: Vec<ActivityItem> = vm
        .visible(now)
        .into_iter()
        .map(|r| ActivityItem {
            badge_status: r.badge,
            badge_label: SharedString::from(r.badge_label),
            title: SharedString::from(r.title),
            subtitle: SharedString::from(r.subtitle),
            countdown: SharedString::from(r.countdown),
            trailing: SharedString::from(r.trailing),
            txid: SharedString::from(r.txid),
        })
        .collect();
    g.set_rows(ModelRc::new(VecModel::from(items)));
    g.set_selected_filter(vm.filter().discriminant());
    g.set_label_query(SharedString::from(vm.label()));
    g.set_label_active(!vm.label().trim().is_empty());
    g.set_loading_more(vm.outstanding() > 0);
    g.set_note(SharedString::from(note.unwrap_or_default()));
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }
    }

    #[test]
    fn filters_match_decisions_1() {
        let mut vm = ActivityVm::new();
        let recv = tx(1, 400, TxStatus::Final, 10);
        let sent = tx(2, 300, TxStatus::Final, -10);
        let neutral = tx(3, 200, TxStatus::Final, 0);
        let labeled = tx_labeled(4, 100, TxStatus::Final, 5, Some("alice"));
        for t in [recv, sent, neutral, labeled] {
            vm.apply_tx(&t);
        }
        // All: the base view (every base row, incl. the net-0 one).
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
        // Label search: exact match (Core queries::history semantics).
        vm.set_label("alice");
        let v = vm.visible(500);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].title, "alice");
        vm.set_label("");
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
        // 450 rows across pages; three share the page-boundary timestamp, so
        // page 2's inclusive `to` re-returns them (decision 3: drop them).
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
        // Page 2: the node returns ts <= 251: the three boundary rows again
        // (dupes — same ts AND same txid as page-1's tail) plus 197 new rows
        // at ts 250..54 = 200 again.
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
        // Re-fetch the SAME page (a stuck `to`): full, but adds nothing → stop.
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
        assert_eq!(vm.visible(1_700_000_000)[0].badge, BadgeStatus::Final);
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
        // The replacement is visible in the view, not just in the store.
        let finals = vm.visible(1_700_000_000);
        assert!(finals.iter().all(|r| r.badge == BadgeStatus::Final));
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
        // Asset rows do not leak into the base view.
        vm.set_filter(Filter::All);
        assert!(vm.visible(600).iter().all(|r| r.title == "Raptoreum"));
    }

    #[test]
    fn badge_label_is_the_confirmation_count() {
        // Claude 11-10: the Confirmed badge shows its count ("Confirmed 3").
        let mut vm = ActivityVm::new();
        vm.apply_tx(&tx(1, 100, TxStatus::Confirmed, 1));
        vm.apply_tx(&tx(2, 90, TxStatus::Instant, 1));
        vm.apply_tx(&tx(3, 80, TxStatus::Final, 1));
        // The row's height is 101 (the helper's 100 + id); tip 103 → 3.
        vm.set_tip(103);
        let v = vm.visible(200);
        assert_eq!(v[0].badge, BadgeStatus::Confirmed);
        assert_eq!(v[0].badge_label, "3");
        assert_eq!(v[1].badge, BadgeStatus::Instant);
        assert_eq!(v[1].badge_label, "");
        assert_eq!(v[2].badge, BadgeStatus::Final);
        assert_eq!(v[2].badge_label, "");
        // No tip: the count cannot be computed → empty label (word only).
        let mut v2 = ActivityVm::new();
        v2.apply_tx(&tx(1, 100, TxStatus::Confirmed, 1));
        assert_eq!(v2.visible(200)[0].badge_label, "");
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
    fn note_shows_once_per_status() {
        let now = 1_700_000_300;
        let mut vm = ActivityVm::new();
        vm.apply_tx(&tx(1, 1_700_000_000, TxStatus::Final, 1));
        // Final not yet explained → the first sync shows its note once.
        assert_eq!(vm.take_note(now), Some(format::FINAL_NOTE));
        assert_eq!(vm.take_note(now), None, "the note never repeats");
        // An Instant row appears later: its note shows exactly once.
        vm.apply_tx(&tx(2, 1_700_000_200, TxStatus::Instant, 1));
        assert_eq!(vm.take_note(now), Some(format::INSTANT_NOTE));
        assert_eq!(vm.take_note(now), None);
        vm.apply_tx(&tx(3, 1_700_000_250, TxStatus::Instant, 1));
        assert_eq!(
            vm.take_note(now),
            None,
            "a second Instant row is already explained"
        );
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
    fn query_for_builds_each_page_shape() {
        // First base page.
        let q = query_for(&None, None, None);
        assert_eq!(
            (q.limit, q.to, q.label, q.asset_id),
            (Some(PAGE_SIZE), None, None, None)
        );
        // A later base page: `to` = the oldest loaded timestamp.
        let q = query_for(&None, None, Some(251));
        assert_eq!(q.to, Some(251));
        // A label page.
        let q = query_for(&None, Some("alice"), Some(10));
        assert_eq!(q.label.as_deref(), Some("alice"));
        // An asset page: the asset id, no label.
        let ctx = Some(AssetRef {
            asset_id: "aaa".into(),
            name: "X".into(),
        });
        let q = query_for(&ctx, None, Some(5));
        assert_eq!(q.asset_id.as_deref(), Some("aaa"));
        assert_eq!(q.label, None);
    }

    #[test]
    fn filter_discriminants_roundtrip() {
        for d in 0..4 {
            assert_eq!(Filter::from_ui(d).discriminant(), d);
        }
        assert_eq!(Filter::from_ui(99), Filter::All, "out of range → All");
    }
}
