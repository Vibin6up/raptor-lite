//! Assets screen (P5-A4-1, PLAN §7.2/§6.8): held-asset balances, unique (NFT)
//! ID ranges and the per-asset metadata source state.
//!
//! The VM holds the `Core::assets` balances plus each asset's cached metadata
//! source (`Core::asset_meta_source`, P4-A3) and formats everything the two
//! screens bind (PLAN §7 rule 1: no logic in
//! `ui/screens/assets.slint` / `ui/screens/asset-detail.slint`):
//!
//! - the row name — the metadata name (a sub-asset arrives `ROOT|sub`, the way
//!   Core shows it) or, when the row is unverified, a short id;
//! - the amount — in the asset's decimals when verified, raw base units
//!   otherwise; for unique assets the amount IS the unique count;
//! - the unique ranges as `#0–#99, #150` (the `[start, end)` pairs from
//!   `Core::assets`, end exclusive);
//! - the metadata status — PLAN §6.8 (Fable 041): an asset send stays DISABLED
//!   until the decimals come from a verified source. The detail screen's Send
//!   button mirrors that state; the send itself (→ the review sheet) is
//!   P5-A4-1b.
//!
//! The detail screen (route `Screen::AssetDetail`) reads the same VM state for
//! one selected asset id — a row tap selects it, no extra fetch.

use std::collections::HashMap;

use rl_core::api::AssetBalance;
use rl_core::{AssetMeta, MetaSource};

use crate::vm::format;
use crate::vm::router::Screen;
use crate::{
    App, AssetDetail as AssetDetailGlobal, AssetRow as AssetRowGlobal, Assets as AssetsGlobal,
};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// The first-sight explanation (PLAN §7.1: every RTM concept gets one line on
/// first sight — the assets screen is where assets are explained).
pub const ASSET_NOTE: &str = "An asset is a token on Raptoreum: a fungible amount, or a set of \
unique IDs (NFTs), tracked per asset.";

/// One row of the list (the VM formats; the screen binds).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetRowView {
    /// The asset id (the creating NewAsset txid's display hex).
    pub asset_id: String,
    /// The metadata name (a sub-asset arrives `ROOT|sub`) when verified, else
    /// the short id.
    pub name: String,
    /// The amount: in the asset's decimals when verified (for unique assets
    /// that is the unique count), raw base units otherwise.
    pub amount: String,
    /// The unique-ID ranges (`"#0–#99, #150"`), empty for non-unique rows or
    /// unverified rows (without metadata the uniqueness is unknown).
    pub ranges: String,
    /// True when the metadata is missing or unverified: the row shows the
    /// short id, raw base units and the "sending disabled" badge (PLAN §6.8).
    pub unverified: bool,
}

/// The detail screen's view for one selected asset (the VM formats).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetDetailView {
    /// A selected asset is known to the held list (else the empty state).
    pub has_asset: bool,
    /// The metadata name (verified) or the short id.
    pub name: String,
    /// The full asset id (display hex).
    pub asset_id: String,
    /// The metadata status word for the badge: "Verified", "Unverified" or
    /// "No metadata".
    pub status: String,
    /// PLAN §6.8: the Send button is enabled only for a verified source.
    pub send_enabled: bool,
    /// The amount: in the asset's decimals when verified (for unique assets
    /// the unique count), raw base units otherwise.
    pub amount: String,
    /// The unit line under the amount: the name (plus " · N NFT" for unique
    /// assets), empty when unverified.
    pub unit: String,
    /// The decimals (`"4"`), empty when the metadata is unknown.
    pub decimals: String,
    /// The unique-ID ranges, empty when unknown or non-unique.
    pub ranges: String,
}

/// The assets screen VM (P5-A4-1): the held balances, each asset's metadata
/// source and the selected asset (for the detail screen).
#[derive(Debug)]
pub struct AssetsVm {
    /// The route this screen occupies.
    _screen: Screen,
    /// The held assets (`Core::assets`; Core's order is preserved).
    balances: Vec<AssetBalance>,
    /// Each asset's cached metadata source (`Core::asset_meta_source`);
    /// absent = no resolved row (rung 4: only the id is known).
    sources: HashMap<String, MetaSource>,
    /// The last rows written to the global (identical views are not re-written).
    last_view: Vec<AssetRowView>,
    /// The last note written to the global (`None` = nothing written yet).
    last_note: Option<&'static str>,
    /// Whether the user already acted (a row tap): the first-visit note is
    /// then gone for good.
    note_hidden: bool,
    /// The asset the detail screen shows (a row tap selects it).
    selected: Option<String>,
    /// The last detail written to the global (identical views are not re-written).
    last_detail: AssetDetailView,
}

impl AssetsVm {
    /// A fresh screen VM (no balances, nothing selected).
    #[must_use]
    pub fn new() -> Self {
        Self {
            _screen: Screen::Assets,
            balances: Vec::new(),
            sources: HashMap::new(),
            last_view: Vec::new(),
            last_note: None,
            note_hidden: false,
            selected: None,
            last_detail: AssetDetailView::default(),
        }
    }

    /// The fetch result (the node-less UI tests feed the same shape straight
    /// in): the held balances plus each asset's metadata source.
    pub fn set_assets(
        &mut self,
        balances: Vec<AssetBalance>,
        sources: HashMap<String, MetaSource>,
    ) {
        self.balances = balances;
        self.sources = sources;
    }

    /// The note text for the current sync (PLAN §7.1): the explanation
    /// shows from the first visit until the user acts — a data refresh must
    /// not flash it away, so it is sticky, not one-shot.
    #[must_use]
    pub fn note_text(&mut self) -> &'static str {
        if self.note_hidden {
            return "";
        }
        ASSET_NOTE
    }

    /// The user acted (a row tap): the first-visit explanation is no longer
    /// needed and stays gone.
    pub fn hide_note(&mut self) {
        self.note_hidden = true;
    }

    /// The selected asset (for the detail screen).
    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Select the asset the detail screen should show (a row tap; an id the
    /// held list does not know simply renders the detail's empty state). The
    /// tap also retires the first-visit note (the user acted).
    pub fn open_detail(&mut self, asset_id: &str) {
        self.selected = Some(asset_id.to_owned());
        self.hide_note();
    }

    /// The list rows (Core's order preserved).
    #[must_use]
    pub fn view(&self) -> Vec<AssetRowView> {
        self.balances
            .iter()
            .map(|b| row_view(b, self.sources.get(&b.asset_id).copied()))
            .collect()
    }

    /// The detail view for the selected asset (empty state when none is
    /// selected or the id left the held list).
    #[must_use]
    pub fn detail_view(&self) -> AssetDetailView {
        let Some(b) = self
            .selected
            .as_deref()
            .and_then(|id| self.balances.iter().find(|b| b.asset_id == id))
        else {
            return AssetDetailView::default();
        };
        let source = self.sources.get(&b.asset_id).copied();
        let (status, verified) = status_of(b.meta.as_ref(), source);
        if let (true, Some(m)) = (verified, b.meta.as_ref()) {
            let unit = if m.unique {
                format!(
                    "{} · {} NFT",
                    m.name,
                    format::group_digits(unique_count(&b.unique_ids))
                )
            } else {
                m.name.clone()
            };
            return AssetDetailView {
                has_asset: true,
                name: m.name.clone(),
                asset_id: b.asset_id.clone(),
                status,
                send_enabled: true,
                amount: decimal_amount(b.balance, m.decimals),
                unit,
                decimals: m.decimals.to_string(),
                ranges: if m.unique {
                    ranges_text(&b.unique_ids)
                } else {
                    String::new()
                },
            };
        }
        // Unverified (or the verified-without-metadata invariant broken):
        // the short id, raw base units, sending disabled (PLAN §6.8).
        AssetDetailView {
            has_asset: true,
            name: short_id(&b.asset_id),
            asset_id: b.asset_id.clone(),
            status,
            send_enabled: false,
            amount: grouped_i64(b.balance),
            unit: String::new(),
            decimals: String::new(),
            ranges: String::new(),
        }
    }
}

impl Default for AssetsVm {
    fn default() -> Self {
        Self::new()
    }
}

/// One list row (decision 1): verified → the metadata name (a sub-asset
/// arrives `ROOT|sub`) + the amount in the asset's decimals (for unique assets
/// the unique count) + the ID ranges; unverified (metadata `None` or the
/// source not `Verified`) → the short id, raw base units and the badge
/// (PLAN §6.8, Fable 041 — sending stays disabled).
pub fn row_view(balance: &AssetBalance, source: Option<MetaSource>) -> AssetRowView {
    // PLAN §6.8: verified = the metadata is resolved AND from a Verified
    // source — otherwise the row shows the short id and raw base units.
    if let (true, Some(m)) = (source == Some(MetaSource::Verified), balance.meta.as_ref()) {
        return AssetRowView {
            asset_id: balance.asset_id.clone(),
            name: m.name.clone(),
            amount: decimal_amount(balance.balance, m.decimals),
            ranges: if m.unique {
                ranges_text(&balance.unique_ids)
            } else {
                String::new()
            },
            unverified: false,
        };
    }
    AssetRowView {
        asset_id: balance.asset_id.clone(),
        name: short_id(&balance.asset_id),
        amount: grouped_i64(balance.balance),
        ranges: String::new(),
        unverified: true,
    }
}

/// The metadata status word + the verified flag (PLAN §6.8): only a `Verified`
/// source with resolved metadata allows sending.
fn status_of(meta: Option<&AssetMeta>, source: Option<MetaSource>) -> (String, bool) {
    let verified = meta.is_some() && source == Some(MetaSource::Verified);
    let status = match source {
        Some(MetaSource::Unverified) => "Unverified",
        Some(MetaSource::Raw) | None => "No metadata",
        Some(MetaSource::Verified) => {
            if verified {
                "Verified"
            } else {
                // A Verified source without resolved metadata cannot exist (the
                // resolver marks Verified only for a proven NewAsset payload,
                // which carries the metadata) — treat it as unusable anyway.
                "Unverified"
            }
        }
    };
    (status.to_owned(), verified)
}

/// A held-asset amount in the asset's decimals (0–8): base units divided by
/// 10^(8−decimals) — Core's `validateAmount` divisor table (`assets.cpp`) —
/// the integer part digit-grouped, the fractional part
/// trailing-zero-trimmed (12_500_000 at 2 → `"12.5"`, 10 at 8 → `"10"`).
#[must_use]
pub fn decimal_amount(base: i64, decimals: u8) -> String {
    let d = u32::from(decimals.min(8));
    let neg = base < 0;
    let mag = if neg {
        u64::try_from(i64::abs(base)).unwrap_or(u64::MAX)
    } else {
        u64::try_from(base).unwrap_or(u64::MAX)
    };
    let divisor = 10u64.pow(8 - d);
    let int_part = mag / divisor;
    let frac = mag % divisor;
    let mut out = format::group_digits(int_part);
    if frac > 0 {
        let padded = format!("{:0width$}", frac, width = (8 - d) as usize);
        let trimmed = padded.trim_end_matches('0');
        if !trimmed.is_empty() {
            out.push('.');
            out.push_str(trimmed);
        }
    }
    if neg {
        out.insert(0, '-');
    }
    out
}

/// A signed base-unit count, digit-grouped (raw units for an unverified row).
#[must_use]
pub fn grouped_i64(n: i64) -> String {
    if n < 0 {
        format!(
            "-{}",
            format::group_digits(u64::try_from(i64::abs(n)).unwrap_or(u64::MAX))
        )
    } else {
        format::group_digits(u64::try_from(n).unwrap_or(0))
    }
}

/// The unique-id ranges as display text (decision 1): the flat
/// `[start, end, …]` pairs (end exclusive) become `#0–#99, #150` — a single id
/// is `#5`, and adjacent or overlapping pairs merge into one range.
#[must_use]
pub fn ranges_text(ids: &[u64]) -> String {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < ids.len() {
        let start = ids[i];
        let mut end = ids[i + 1];
        i += 2;
        while i + 1 < ids.len() && ids[i] <= end {
            end = end.max(ids[i + 1]);
            i += 2;
        }
        out.push(if end == start + 1 {
            format!("#{start}")
        } else {
            format!("#{start}–#{}", end - 1)
        });
    }
    out.join(", ")
}

/// The number of unique ids held (the sum of the merged range lengths).
#[must_use]
pub fn unique_count(ids: &[u64]) -> u64 {
    let mut out = 0u64;
    let mut i = 0;
    while i + 1 < ids.len() {
        let start = ids[i];
        let mut end = ids[i + 1];
        i += 2;
        while i + 1 < ids.len() && ids[i] <= end {
            end = end.max(ids[i + 1]);
            i += 2;
        }
        out += end.saturating_sub(start);
    }
    out
}

/// The short-id display name (the activity screen's convention): the first 8
/// chars + an ellipsis for a longer id, as-is when already short.
#[must_use]
pub fn short_id(id: &str) -> String {
    if id.len() > 8 {
        format!("{}…", &id[..8])
    } else {
        id.to_owned()
    }
}

/// Write the `Assets` global from the VM state (the rows model + the
/// first-sight note). An identical view is not re-written.
pub fn sync_to_global(app: &App, vm: &mut AssetsVm) {
    let note = vm.note_text();
    let rows = vm.view();
    if rows == vm.last_view && Some(note) == vm.last_note {
        return;
    }
    let g = app.global::<AssetsGlobal>();
    g.set_rows(rows_model(&rows));
    g.set_note(note.into());
    vm.last_view = rows;
    vm.last_note = Some(note);
}

/// Write the `AssetDetail` global from the VM state (the selected asset's
/// detail). An identical view is not re-written.
pub fn sync_detail_to_global(app: &App, vm: &mut AssetsVm) {
    let v = vm.detail_view();
    if v == vm.last_detail {
        return;
    }
    let g = app.global::<AssetDetailGlobal>();
    g.set_has_asset(v.has_asset);
    g.set_name(v.name.clone().into());
    g.set_asset_id(v.asset_id.clone().into());
    g.set_status(v.status.clone().into());
    g.set_send_enabled(v.send_enabled);
    g.set_amount(v.amount.clone().into());
    g.set_unit(v.unit.clone().into());
    g.set_decimals(v.decimals.clone().into());
    g.set_ranges(v.ranges.clone().into());
    vm.last_detail = v;
}

fn rows_model(rows: &[AssetRowView]) -> ModelRc<AssetRowGlobal> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|r| AssetRowGlobal {
                asset_id: SharedString::from(r.asset_id.as_str()),
                name: SharedString::from(r.name.as_str()),
                amount: SharedString::from(r.amount.as_str()),
                ranges: SharedString::from(r.ranges.as_str()),
                unverified: r.unverified,
            })
            .collect::<Vec<_>>(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn aid(prefix: &str) -> String {
        format!("{prefix:0<64}")
    }

    fn meta(name: &str, decimals: u8, unique: bool) -> AssetMeta {
        AssetMeta {
            name: name.to_owned(),
            decimals,
            unique,
        }
    }

    fn bal(id: &str, meta: Option<AssetMeta>, balance: i64, unique_ids: Vec<u64>) -> AssetBalance {
        AssetBalance {
            asset_id: id.to_owned(),
            meta,
            balance,
            unique_ids,
        }
    }

    // ── decimal_amount ───────────────────────────────────────────────────────

    #[test]
    fn decimal_amount_two_decimals() {
        assert_eq!(decimal_amount(12_500_000, 2), "12.5");
        assert_eq!(decimal_amount(12_000_000, 2), "12");
        assert_eq!(decimal_amount(0, 2), "0");
        assert_eq!(decimal_amount(1, 2), "0.000001");
    }

    #[test]
    fn decimal_amount_four_and_zero_decimals() {
        assert_eq!(decimal_amount(12_345_000, 4), "1,234.5");
        assert_eq!(decimal_amount(101_000_000_000, 0), "1,010");
        assert_eq!(decimal_amount(123_000_000_000, 0), "1,230");
    }

    #[test]
    fn decimal_amount_eight_decimals_and_grouping() {
        assert_eq!(decimal_amount(10, 8), "10");
        assert_eq!(decimal_amount(1_234_567_890, 0), "12.3456789");
        assert_eq!(decimal_amount(-12_500_000, 2), "-12.5");
    }

    // ── ranges_text / unique_count (decision 1: `#0–#99, #150`) ──────────────

    #[test]
    fn ranges_text_card_example() {
        assert_eq!(ranges_text(&[0, 100, 150, 151]), "#0–#99, #150");
    }

    #[test]
    fn ranges_text_single_ids_and_empty() {
        assert_eq!(ranges_text(&[5, 6]), "#5");
        assert_eq!(ranges_text(&[]), "");
        assert_eq!(ranges_text(&[5]), ""); // a malformed odd tail is dropped
    }

    #[test]
    fn ranges_text_merges_adjacent_and_overlapping() {
        assert_eq!(ranges_text(&[0, 5, 5, 10]), "#0–#9");
        assert_eq!(ranges_text(&[0, 10, 5, 15]), "#0–#14");
        assert_eq!(unique_count(&[0, 10, 5, 15]), 15);
        assert_eq!(unique_count(&[0, 100, 150, 151]), 101);
    }

    // ── short_id ─────────────────────────────────────────────────────────────

    #[test]
    fn short_id_truncates_long_ids_only() {
        assert_eq!(short_id(&aid("a1b2")), "a1b20000…");
        assert_eq!(short_id("abc"), "abc");
    }

    // ── status_of (PLAN §6.8: sending disabled until verified) ───────────────

    #[test]
    fn status_of_verified_requires_metadata() {
        assert_eq!(
            status_of(Some(&meta("A", 0, false)), Some(MetaSource::Verified)),
            ("Verified".to_owned(), true)
        );
        assert_eq!(
            status_of(None, Some(MetaSource::Verified)),
            ("Unverified".to_owned(), false)
        );
    }

    #[test]
    fn status_of_unverified_and_raw() {
        assert_eq!(
            status_of(Some(&meta("A", 0, false)), Some(MetaSource::Unverified)),
            ("Unverified".to_owned(), false)
        );
        assert_eq!(
            status_of(None, Some(MetaSource::Raw)),
            ("No metadata".to_owned(), false)
        );
        assert_eq!(status_of(None, None), ("No metadata".to_owned(), false));
    }

    // ── row_view (decision 1) ────────────────────────────────────────────────

    #[test]
    fn row_verified_fungible() {
        let b = bal(
            &aid("gam"),
            Some(meta("GAMMA", 2, false)),
            12_500_000,
            Vec::new(),
        );
        let r = row_view(&b, Some(MetaSource::Verified));
        assert_eq!(r.name, "GAMMA");
        assert_eq!(r.amount, "12.5");
        assert_eq!(r.ranges, "");
        assert!(!r.unverified);
    }

    #[test]
    fn row_verified_sub_asset_keeps_root_pipe_sub_name() {
        let b = bal(
            &aid("sub"),
            Some(meta("ROOT|sub", 0, false)),
            1_000_000_000,
            Vec::new(),
        );
        let r = row_view(&b, Some(MetaSource::Verified));
        assert_eq!(r.name, "ROOT|sub");
        assert_eq!(r.amount, "10");
    }

    #[test]
    fn row_verified_unique_shows_count_and_ranges() {
        let b = bal(
            &aid("pfp"),
            Some(meta("PFP", 0, true)),
            10_100_000_000,
            vec![0, 100, 150, 151],
        );
        let r = row_view(&b, Some(MetaSource::Verified));
        assert_eq!(r.name, "PFP");
        assert_eq!(r.amount, "101");
        assert_eq!(r.ranges, "#0–#99, #150");
        assert!(!r.unverified);
    }

    #[test]
    fn row_unverified_shows_short_id_raw_units_and_badge() {
        let b = bal(&aid("a1b2"), None, 12_000_000, vec![0, 100]);
        let r = row_view(&b, None);
        assert_eq!(r.name, "a1b20000…");
        assert_eq!(r.amount, "12,000,000");
        assert_eq!(r.ranges, "");
        assert!(r.unverified);

        // Metadata from an UNVERIFIED source is equally unusable (PLAN §6.8):
        // the row still shows the short id and raw base units.
        let b = bal(
            &aid("a1b2"),
            Some(meta("N", 4, false)),
            12_000_000,
            Vec::new(),
        );
        let r = row_view(&b, Some(MetaSource::Unverified));
        assert!(r.unverified, "an unverified source disables the row");
        assert_eq!(r.name, "a1b20000…");
        assert_eq!(r.amount, "12,000,000");
    }

    // ── AssetsVm: note, selection, detail ────────────────────────────────────

    #[test]
    fn note_is_sticky_until_the_user_acts() {
        let mut vm = AssetsVm::new();
        assert_eq!(vm.note_text(), ASSET_NOTE);
        assert_eq!(
            vm.note_text(),
            ASSET_NOTE,
            "sticky: a data refresh must not flash it away"
        );
        vm.hide_note();
        assert_eq!(vm.note_text(), "", "once the user acts, it is gone");
    }

    #[test]
    fn detail_view_verified_unique() {
        let mut vm = AssetsVm::new();
        let id = aid("pfp");
        vm.set_assets(
            vec![bal(
                &id,
                Some(meta("PFP", 0, true)),
                10_100_000_000,
                vec![0, 100, 150, 151],
            )],
            HashMap::from([(id.clone(), MetaSource::Verified)]),
        );
        vm.open_detail(&id);
        let v = vm.detail_view();
        assert!(v.has_asset);
        assert_eq!(v.name, "PFP");
        assert_eq!(v.status, "Verified");
        assert!(v.send_enabled);
        assert_eq!(v.amount, "101");
        assert_eq!(v.unit, "PFP · 101 NFT");
        assert_eq!(v.decimals, "0");
        assert_eq!(v.ranges, "#0–#99, #150");
    }

    #[test]
    fn detail_view_unverified_disables_send() {
        let mut vm = AssetsVm::new();
        let id = aid("unk");
        vm.set_assets(vec![bal(&id, None, 12_000_000, Vec::new())], HashMap::new());
        vm.open_detail(&id);
        let v = vm.detail_view();
        assert!(v.has_asset);
        assert_eq!(v.name, "unk00000…");
        assert_eq!(v.status, "No metadata");
        assert!(!v.send_enabled, "PLAN §6.8: sending stays disabled");
        assert_eq!(v.amount, "12,000,000");
        assert_eq!(v.unit, "");
        assert_eq!(v.decimals, "");
    }

    #[test]
    fn detail_view_missing_selection_is_empty_state() {
        let vm = AssetsVm::new();
        assert!(!vm.detail_view().has_asset);
        let mut vm = AssetsVm::new();
        vm.open_detail("never-held");
        assert!(
            !vm.detail_view().has_asset,
            "an unknown id shows the empty state"
        );
    }

    #[test]
    fn view_preserves_core_order() {
        let mut vm = AssetsVm::new();
        vm.set_assets(
            vec![
                bal(&aid("z"), Some(meta("Z", 0, false)), 1, Vec::new()),
                bal(&aid("a"), Some(meta("A", 0, false)), 2, Vec::new()),
            ],
            HashMap::new(),
        );
        let v = vm.view();
        assert_eq!(v[0].name, "z0000000…"); // unverified (no source) → short id
        assert_eq!(v[1].name, "a0000000…");
    }

    /// The MetaSource round-trips its stored form (the cache table's string).
    #[test]
    fn meta_source_round_trip() {
        assert_eq!(
            MetaSource::from_str("verified").expect("parses"),
            MetaSource::Verified
        );
    }
}
