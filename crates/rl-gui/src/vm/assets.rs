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
//!   button mirrors that state, and the send itself (P5-A4-1b, decision 2):
//!   the form holds address + amount in the asset's decimals (fungible) or
//!   the chosen unique IDs (unique), validated here (no logic in `.slint`);
//!   `wire_asset_send` fires `Core::draft_asset_send` through the shared
//!   review door and opens the SAME review sheet + confirm path as the send
//!   flow (`src/vm/send.rs`'s `ReviewVm` — reused, not copied).
//!
//! The detail screen (route `Screen::AssetDetail`) reads the same VM state for
//! one selected asset id — a row tap selects it, no extra fetch.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rl_core::api::{AssetBalance, AssetSendRequest, CoreError, Draft};
use rl_core::{Address, AssetMeta, Chain, MetaSource, Params};

use crate::vm::AppVm;
use crate::vm::format;
use crate::vm::router::Screen;
use crate::vm::send;
use crate::{
    App, AssetDetail as AssetDetailGlobal, AssetRow as AssetRowGlobal, Assets as AssetsGlobal,
};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// One unique id = one RTM-scale coin (rl-wallet's `ASSET_COIN`; the frozen
/// API `AssetSendRequest::amount` counts in those base units): a unique spend
/// of N ids costs `N * ASSET_UNIT`, and the review sheet divides back to the
/// id-range display.
pub const ASSET_UNIT: i64 = 100_000_000;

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
    /// The selected asset is unique (the verified metadata says so): the
    /// send form swaps its amount field for the unique-ID field.
    pub is_unique: bool,
}

/// The detail screen's send-form state (P5-A4-1b): the validation errors and
/// the send button's state. The field VALUES are the user's input (two-way
/// bound, never written back); only the VM-side state is synced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetFormView {
    /// The address field's error ("Invalid address: …"), empty when ok.
    pub address_error: String,
    /// The amount field's error (parse / positive / balance), empty when ok.
    pub amount_error: String,
    /// The unique-ID field's error (not held / listed twice), empty when ok.
    pub unique_error: String,
    /// The selected asset is unique (the amount field is replaced by the
    /// unique-ID field).
    pub is_unique: bool,
    /// The form is complete and valid (the Send button enables on top of the
    /// verified-only `send_enabled`).
    pub send_ready: bool,
    /// A `draft_asset_send` is in flight (the double-send guard).
    pub send_busy: bool,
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
    /// The last form state written to the global (identical views are not re-written).
    last_form: AssetFormView,
    /// The wallet's chain (from `AppVm::set_gui_settings`): address parsing
    /// validates against the chain's address params.
    chain: Chain,
    // ── the send form (P5-A4-1b): the user's input, validated here ────────
    /// The address field's text (two-way bound; never written back).
    address: String,
    /// The fungible amount field's text (in the asset's decimals).
    amount: String,
    /// The unique-ID field's text (`"5"` or `"5, 7-9"`).
    unique: String,
    /// The address field's error (empty = valid or empty).
    address_error: String,
    /// The amount field's error.
    amount_error: String,
    /// The unique-ID field's error.
    unique_error: String,
    /// A `draft_asset_send` is in flight (the double-send guard, decision 2).
    send_in_flight: bool,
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
            last_form: AssetFormView::default(),
            chain: Chain::Mainnet,
            address: String::new(),
            amount: String::new(),
            unique: String::new(),
            address_error: String::new(),
            amount_error: String::new(),
            unique_error: String::new(),
            send_in_flight: false,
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
                is_unique: m.unique,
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
            is_unique: false,
        }
    }

    /// The wallet's chain (from `AppVm::set_gui_settings`): address parsing
    /// validates against the chain's address params.
    pub fn set_chain(&mut self, chain: Chain) {
        self.chain = chain;
    }

    /// The chain's address params (address validation).
    fn params(&self) -> Params {
        match self.chain {
            Chain::Mainnet => Params::MAINNET,
            Chain::Regtest => Params::REGTEST,
        }
    }

    /// The selected asset WITH verified metadata (PLAN §6.8): `None` when
    /// nothing is selected, the id left the held list, or the metadata is
    /// missing / unverified — the last case keeps the Send button disabled.
    #[must_use]
    pub fn selected_verified(&self) -> Option<(&AssetBalance, &AssetMeta)> {
        let b = self
            .selected
            .as_deref()
            .and_then(|id| self.balances.iter().find(|b| b.asset_id == id))?;
        let verified = self.sources.get(&b.asset_id) == Some(&MetaSource::Verified);
        let m = b.meta.as_ref()?;
        if !verified {
            return None;
        }
        Some((b, m))
    }

    /// The address field's text changed (the screen callback): store it and
    /// re-validate (empty clears the error; otherwise parse against the
    /// chain's address params — Core re-validates at draft time).
    pub fn set_address(&mut self, text: &str) {
        self.address = text.to_owned();
        if self.address.is_empty() {
            self.address_error = String::new();
            return;
        }
        self.address_error = match Address::parse(&self.address, &self.params()) {
            Ok(_) => String::new(),
            Err(e) => format!("Invalid address: {e}"),
        };
    }

    /// The fungible amount field's text changed: store it and re-validate
    /// against the SELECTED asset's decimals and balance (Core re-validates
    /// at draft time). With nothing verifiable (no verified selection), the
    /// error clears — the field is hidden then anyway.
    pub fn set_amount(&mut self, text: &str) {
        self.amount = text.to_owned();
        let Some((b, m)) = self.selected_verified() else {
            self.amount_error = String::new();
            return;
        };
        if self.amount.trim().is_empty() {
            self.amount_error = String::new();
            return;
        }
        let base = match parse_asset_amount_to_base(&self.amount, m.decimals) {
            Ok(base) => base,
            Err(e) => {
                self.amount_error = e;
                return;
            }
        };
        self.amount_error = if base <= 0 {
            "The amount must be greater than 0".to_owned()
        } else if base > b.balance {
            format!(
                "Exceeds the held amount ({})",
                decimal_amount(b.balance, m.decimals)
            )
        } else {
            String::new()
        };
    }

    /// The unique-ID field's text changed (`"5"` or `"5, 7-9"`): store it and
    /// re-validate every expanded id against the held `[start, end)` ranges
    /// (Core re-validates at draft time). With nothing verifiable (no
    /// verified unique selection), the error clears — the field is hidden
    /// then anyway.
    pub fn set_unique(&mut self, text: &str) {
        self.unique = text.to_owned();
        let Some((b, m)) = self.selected_verified() else {
            self.unique_error = String::new();
            return;
        };
        if !m.unique || self.unique.trim().is_empty() {
            self.unique_error = String::new();
            return;
        }
        self.unique_error = match parse_unique_selection(&self.unique, &b.unique_ids) {
            Ok(_) => String::new(),
            Err(e) => e,
        };
    }

    /// The form is complete and valid (the Send button enables on top of the
    /// verified-only `send_enabled`): the address parses, and — fungible —
    /// the amount parses, is positive and fits the balance; unique — the
    /// selection parses against the held ranges.
    #[must_use]
    pub fn can_send(&self) -> bool {
        if self.send_in_flight {
            return false;
        }
        let Some((_, m)) = self.selected_verified() else {
            return false;
        };
        if self.address.is_empty() || !self.address_error.is_empty() {
            return false;
        }
        if m.unique {
            !self.unique.trim().is_empty() && self.unique_error.is_empty()
        } else {
            !self.amount.trim().is_empty() && self.amount_error.is_empty()
        }
    }

    /// A `draft_asset_send` is in flight (the double-send guard, decision 2).
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.send_in_flight
    }

    /// Send pressed: the draft goes in flight (the form freezes until the
    /// result lands).
    pub fn begin_send(&mut self) {
        self.send_in_flight = true;
    }

    /// The draft result landed: the form unfreezes.
    pub fn end_send(&mut self) {
        self.send_in_flight = false;
    }

    /// Build the `AssetSendRequest` for the current form (decision 2):
    ///
    /// - fungible — `to` + `amount` in the asset's decimals (base units,
    ///   `unique_ids` empty);
    /// - unique — `to` + the chosen ids EXPANDED from the `[start, end)`
    ///   ranges (each held exactly once), `amount` = `N * ASSET_UNIT`.
    ///
    /// `None` when the form is incomplete (a defensive re-check; the Send
    /// button is disabled then anyway).
    #[must_use]
    pub fn build_asset_request(&self) -> Option<AssetSendRequest> {
        let (b, m) = self.selected_verified()?;
        if self.address.is_empty() || !self.address_error.is_empty() {
            return None;
        }
        let Ok(to) = Address::parse(&self.address, &self.params()) else {
            return None;
        };
        if m.unique {
            let ids = parse_unique_selection(&self.unique, &b.unique_ids).ok()?;
            return Some(AssetSendRequest {
                to,
                asset_id: b.asset_id.clone(),
                amount: ids.len() as i64 * ASSET_UNIT,
                unique_ids: ids,
                fee_rate_sats_per_vb: None,
            });
        }
        let base = parse_asset_amount_to_base(&self.amount, m.decimals).ok()?;
        if base <= 0 || base > b.balance {
            return None;
        }
        Some(AssetSendRequest {
            to,
            asset_id: b.asset_id.clone(),
            amount: base,
            unique_ids: Vec::new(),
            fee_rate_sats_per_vb: None,
        })
    }

    /// The verified display context for the review sheet (the asset's name +
    /// decimals — the output rows' unit).
    #[must_use]
    pub fn asset_display(&self) -> Option<(String, u8)> {
        let (b, m) = self.selected_verified()?;
        let _ = b;
        Some((m.name.clone(), m.decimals))
    }

    /// The form state for the sync (the errors, the field swap and the send
    /// button's state).
    #[must_use]
    pub fn form_view(&self) -> AssetFormView {
        AssetFormView {
            address_error: self.address_error.clone(),
            amount_error: self.amount_error.clone(),
            unique_error: self.unique_error.clone(),
            is_unique: self.selected_verified().is_some_and(|(_, m)| m.unique),
            send_ready: self.can_send(),
            send_busy: self.send_in_flight,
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

/// A held-asset amount on Core's 10^8 (COIN) grid, like RTM: base units
/// divided by 10^8, with at most `decimals` (0–8) fraction digits — Core's
/// display convention (`listassetsbalance` divides by COIN regardless of
/// `decimalPoint`; QT's `formatWithCustomName` does the same, and the
/// `validateAmount` divisor table only bounds *input*, see ERRATA.md).
/// The integer part is digit-grouped, the fractional part truncated to
/// `decimals` digits (Core's integer arithmetic) and trailing-zero-trimmed
/// (1_250_000_000 at 2 → `"12.5"`, 12_500_000 at 2 → `"0.12"`, 10 at 8 →
/// `"0.0000001"`).
#[must_use]
pub fn decimal_amount(base: i64, decimals: u8) -> String {
    const COIN: u64 = 100_000_000;
    let d = u32::from(decimals.min(8));
    let neg = base < 0;
    let mag = if neg {
        u64::try_from(i64::abs(base)).unwrap_or(u64::MAX)
    } else {
        u64::try_from(base).unwrap_or(u64::MAX)
    };
    let int_part = mag / COIN;
    let frac_kept = if d == 0 {
        0
    } else {
        (mag % COIN) / 10u64.pow(8 - d)
    };
    let mut out = format::group_digits(int_part);
    if frac_kept > 0 {
        let padded = format!("{:0width$}", frac_kept, width = d as usize);
        let trimmed = padded.trim_end_matches('0');
        out.push('.');
        out.push_str(trimmed);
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

/// Parse a fungible amount typed in the asset's decimals (0–8) into base
/// units (`"12.5"` at 2 → `1_250_000_000`): plain digits, at most one dot,
/// no more than `decimals` fractional places (the step rule falls out of it),
/// a value that fits an `i64`. Everything else is a typed error (rule 5:
/// never a panic on user text).
pub fn parse_asset_amount_to_base(s: &str, decimals: u8) -> Result<i64, String> {
    let s = s.trim();
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    // "", ".", "abc", "-5" or "1.2.3" (the second dot lands in `frac_part`)
    // — anything that is not `digits? . digits?`.
    if !digits(int_part) || !frac_part.is_empty() && !digits(frac_part) {
        return Err(format!("'{s}' is not a plain decimal number"));
    }
    let d = decimals as usize;
    if frac_part.len() > d {
        return Err(format!(
            "'{s}' has more than {d} decimal place(s) (this asset uses {d})"
        ));
    }
    let int: u128 = int_part
        .parse()
        .map_err(|_| format!("'{s}' is too large"))?;
    let frac: u128 = if frac_part.is_empty() {
        0
    } else {
        format!("{:0<8}", frac_part).parse().unwrap_or(0)
    };
    let base = int
        .checked_mul(10u128.pow(8))
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| format!("'{s}' is too large"))?;
    i64::try_from(base).map_err(|_| format!("'{s}' is too large"))
}

/// One token of the unique-ID selection: `"5"` (one id) or `"7-9"` (the run
/// `7..=9`). Digit-only, `start <= end`.
fn unique_token(tok: &str) -> Result<(u64, u64), String> {
    let digits64 = |t: &str| {
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("'{tok}' is not a unique id or range"));
        }
        t.parse::<u64>()
            .map_err(|_| format!("'{tok}' is out of range"))
    };
    match tok.split_once('-') {
        Some((a, b)) => {
            let lo = digits64(a)?;
            let hi = digits64(b)?;
            if lo > hi {
                return Err(format!("'{tok}': the start id is past the end id"));
            }
            Ok((lo, hi))
        }
        None => {
            let v = digits64(tok)?;
            Ok((v, v))
        }
    }
}

/// A held `[start, end)` range (the flat pairs from `Core::assets`, end
/// exclusive) contains the id.
fn held_range_contains(held: &[u64], id: u64) -> bool {
    let mut i = 0;
    while i + 1 < held.len() {
        let (start, end) = (held[i], held[i + 1]);
        if start <= id && id < end {
            return true;
        }
        i += 2;
    }
    false
}

/// Parse the unique-ID selection text (decision 2: `"5, 7-9"`; ranges are
/// EXPANDED here, only for `AssetSendRequest::unique_ids`) against the held
/// ranges: every expanded id must be held, and no id may appear twice
/// (overlapping tokens / duplicates are a local error — Core would reject
/// the same ids in one tx anyway).
pub fn parse_unique_selection(s: &str, held: &[u64]) -> Result<Vec<u64>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("No unique IDs".to_owned());
    }
    let mut out: Vec<u64> = Vec::new();
    for tok in s.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue; // a trailing comma is not an error
        }
        let (lo, hi) = unique_token(t)?;
        for id in lo..=hi {
            if !held_range_contains(held, id) {
                return Err(format!("#{id} is not held"));
            }
            if out.contains(&id) {
                return Err(format!("#{id} is listed twice"));
            }
            out.push(id);
        }
    }
    if out.is_empty() {
        return Err("No unique IDs".to_owned());
    }
    Ok(out)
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
/// detail PLUS the send form's state — the errors, the amount/unique field
/// swap and the Send button; P5-A4-1b). An identical view is not re-written.
pub fn sync_detail_to_global(app: &App, vm: &mut AssetsVm) {
    let v = vm.detail_view();
    let f = vm.form_view();
    if v == vm.last_detail && f == vm.last_form {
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
    // The send form (P5-A4-1b): the field VALUES are never written back
    // (two-way bound user input — writing would stomp a half-typed value);
    // only the VM-side state is.
    g.set_address_error(f.address_error.clone().into());
    g.set_amount_error(f.amount_error.clone().into());
    g.set_unique_error(f.unique_error.clone().into());
    g.set_is_unique(f.is_unique);
    g.set_send_ready(f.send_ready);
    g.set_send_busy(f.send_busy);
    vm.last_detail = v;
    vm.last_form = f;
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

/// Wire the detail screen's send flow (P5-A4-1b, decision 2 — the card's
/// split of P5-A4-1): the form fields reach the VM on every edit (the VM
/// owns all validation); `send-requested` builds the `AssetSendRequest`
/// (fungible = address + amount in the asset's decimals; unique = the chosen
/// ids expanded from the `[start, end)` ranges), records it on the SHARED
/// review VM (P5-A3-2's — reused, not copied) and fires
/// `Core::draft_asset_send` through `door` (the same door the send flow
/// uses, `send::CoreDoor` in production). The result lands on the UI thread
/// through [`apply_asset_draft`] — success opens the review sheet (route 10,
/// the SAME sheet + confirm path as the send flow); a failure toasts and the
/// form unfreezes.
///
/// Production calls this from `main` beside `wire_send` (the review VM and
/// the door come from there); the headless UI tests call it with a fake door
/// and drive the callbacks by hand (no event loop).
pub fn wire_asset_send(
    app: &Rc<App>,
    app_vm: &Rc<std::sync::Mutex<AppVm>>,
    review: &Arc<std::sync::Mutex<send::ReviewVm>>,
    door: &Arc<dyn send::ReviewDoor>,
) {
    let a = app.clone();
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>()
        .on_address_edited(move |t: SharedString| {
            super::with_vm(&v, |vm| {
                vm.assets.set_address(t.as_str());
                vm.sync_asset_detail();
            });
        });
    let a = app.clone();
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>()
        .on_amount_edited(move |t: SharedString| {
            super::with_vm(&v, |vm| {
                vm.assets.set_amount(t.as_str());
                vm.sync_asset_detail();
            });
        });
    let a = app.clone();
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>()
        .on_unique_edited(move |t: SharedString| {
            super::with_vm(&v, |vm| {
                vm.assets.set_unique(t.as_str());
                vm.sync_asset_detail();
            });
        });
    let a = app.clone();
    let v = app_vm.clone();
    let r = review.clone();
    let d = Arc::clone(door);
    a.global::<AssetDetailGlobal>().on_send_requested(move || {
        let built = {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            match guard.assets.build_asset_request() {
                Some(req) => {
                    // The display context is recorded with the request
                    // (the review sheet renders the output unit from it).
                    let display = guard.assets.asset_display();
                    guard.assets.begin_send(); // the double-send guard
                    Some((req, display))
                }
                None => {
                    // The form is incomplete (Send is disabled anyway):
                    // keep the button's state truthful.
                    guard.sync_asset_detail();
                    None
                }
            }
        };
        let Some((req, display)) = built else {
            return;
        };
        let (name, decimals) = display.unwrap_or_default();
        r.lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_asset_request(req.clone(), name, decimals);
        // The door callback fires on the command thread: post the
        // result on the VM's result channel (the same path every other
        // `Core` call result takes — `AppVm::pump_results` applies it
        // on the UI thread).
        let tx = v.lock().unwrap_or_else(|p| p.into_inner()).results_sender();
        d.draft_asset_send(
            req,
            Box::new(move |res| {
                let _ = tx.send(super::VmResult::AssetDraft(res));
            }),
        );
    });
}

/// Apply a `Core::draft_asset_send` result on the UI thread (the body of
/// [`wire_asset_send`]'s `invoke_from_event_loop`; the headless UI tests
/// call it directly with their door's result): success opens the shared
/// review sheet (route 10 — the SAME sheet + confirm path as the send
/// flow); a failure toasts and the form unfreezes (the sheet stays closed).
pub fn apply_asset_draft(
    app: &App,
    assets: &mut AssetsVm,
    review: &mut send::ReviewVm,
    res: Result<Draft, CoreError>,
) {
    match res {
        Ok(draft) => {
            assets.end_send();
            review.set_draft(draft);
            send::sync_review(app, review);
            app.global::<crate::Router>().set_route(10); // Screen::SendReview
        }
        Err(e) => {
            assets.end_send();
            sync_detail_to_global(app, assets); // the form unfreezes
            app.set_toast_ticks(20);
            app.invoke_toast_show(send::confirm_error_message(&e).into());
        }
    }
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
        // Core's COIN grid: 1_250_000_000 base = 12.5, 12_500_000 base = 0.125 → truncated to 0.12.
        assert_eq!(decimal_amount(1_250_000_000, 2), "12.5");
        assert_eq!(decimal_amount(12_500_000, 2), "0.12");
        assert_eq!(decimal_amount(12_000_000, 2), "0.12");
        assert_eq!(decimal_amount(0, 2), "0");
        assert_eq!(decimal_amount(1, 2), "0");
    }

    #[test]
    fn decimal_amount_four_and_zero_decimals() {
        assert_eq!(decimal_amount(12_345_000, 4), "0.1234");
        assert_eq!(decimal_amount(101_000_000_000, 0), "1,010");
        assert_eq!(decimal_amount(123_000_000_000, 0), "1,230");
    }

    #[test]
    fn decimal_amount_eight_decimals_and_grouping() {
        assert_eq!(decimal_amount(10, 8), "0.0000001");
        // dp=0: whole units only (a unique asset's count), no fraction digits.
        assert_eq!(decimal_amount(1_234_567_890, 0), "12");
        assert_eq!(decimal_amount(-1_250_000_000, 2), "-12.5");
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
            1_250_000_000,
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
