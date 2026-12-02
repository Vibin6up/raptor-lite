//! Assets screen (P5-A4-1, PLAN §7.2/§6.8): held-asset balances, unique (NFT)
//! ID ranges and the per-asset metadata source state.
//!
//! The VM holds the `Core::assets` balances plus each asset's cached metadata
//! source (`Core::asset_meta_source`, P4-A3) and formats everything the two
//! screens bind (PLAN §7 rule 1: no logic in
//! `ui/screens/assets.slint` / `ui/screens/asset-detail.slint`):
//!
//! - the row title — the metadata name (a sub-asset arrives `ROOT|sub`, the
//!   way Core shows it) or, when the row is unverified, "Unverified asset"
//!   (ui-design-pass part 2: the short id then sits in the row's caption);
//! - the row caption — the unique ranges as `#0–#99, #150` (the `[start, end)`
//!   pairs from `Core::assets`, end exclusive) for a verified unique asset,
//!   else the short id + the disabled-sending sentence for an unverified one
//!   (the sentence moved out of the badge into the caption, ui-design-pass
//!   part 2);
//! - the amount — in the asset's decimals when verified, raw base units
//!   otherwise; for unique assets the amount IS the unique count; always
//!   suffixed with the unit: the ticker for a verified asset, "units" for an
//!   unverified one (ui-design-pass part 2);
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

use rl_core::api::{
    AssetBalance, AssetSendRequest, Core, CoreError, Draft, IpfsPreviews, IssueKind, PreviewResult,
    TxDetail,
};
use rl_core::{Address, AssetMeta, Chain, MetaSource, Params};

use crate::core_handle::CoreHandle;
use crate::vm::AppVm;
use crate::vm::activity;
use crate::vm::asset_mint::{self, OwnedRow, OwnerView};
use crate::vm::messages::{self, AmountProblem};
use crate::vm::router::Screen;
use crate::vm::send;
use crate::vm::{format, home};
use crate::{
    ActivityRow, App, AssetDetail as AssetDetailGlobal, AssetRow as AssetRowGlobal,
    Assets as AssetsGlobal,
};
use slint::ComponentHandle;
use slint::Image;
use slint::ModelRc;
use slint::SharedPixelBuffer;
use slint::SharedString;
use slint::VecModel;
use tokio::runtime::Runtime;

/// One unique id = one RTM-scale coin (rl-wallet's `ASSET_COIN`; the frozen
/// API `AssetSendRequest::amount` counts in those base units): a unique spend
/// of N ids costs `N * ASSET_UNIT`, and the review sheet divides back to the
/// id-range display.
pub const ASSET_UNIT: i64 = rl_core::amount::COIN_I64;

/// The first-sight explanation (PLAN §7.1: every RTM concept gets one line on
/// first sight — the assets screen is where assets are explained).
pub const ASSET_NOTE: &str = "An asset is a token on Raptoreum: a fungible amount, or a set of \
unique IDs (NFTs), tracked per asset.";

/// P6-X144: how many rows the page's "Recent activity" section shows — the
/// five newest asset transactions (the owner's 11-30 wish); the full list
/// lives in Activity ("See all").
pub const RECENT_LIMIT: usize = 5;

/// One row of the list (the VM formats; the screen binds).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetRowView {
    /// The asset id (the creating NewAsset txid's display hex).
    pub asset_id: String,
    /// The row title: the metadata name (a sub-asset arrives `ROOT|sub`) when
    /// verified, else "Unverified asset" (ui-design-pass part 2).
    pub name: String,
    /// The second line under the title: the unique-ID ranges (`"#0–#99,
    /// #150"`) for a verified unique asset, else the short id + the
    /// disabled-sending sentence for an unverified one (the sentence moved
    /// from the badge to the caption, ui-design-pass part 2), empty for a
    /// verified non-unique asset.
    pub caption: String,
    /// The amount, already unit-suffixed: the ticker for a verified asset
    /// ("12.5 GAMMA"), "units" for an unverified one ("12,000,000 units")
    /// (ui-design-pass part 2: amounts carry the ticker or "units").
    pub amount: String,
    /// The badge word ("Verified"/"Unverified"); the screen shows the badge
    /// only on unverified rows.
    pub status: String,
    /// True when the metadata is missing or unverified: the row is dimmed,
    /// the badge shows and sending is disabled (PLAN §6.8).
    pub unverified: bool,
    /// P6-AS10: this wallet owns the asset (the `Yours` badge).
    pub yours: bool,
}

/// The detail screen's view for one selected asset (the VM formats).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetDetailView {
    /// A selected asset is known to the held list (else the empty state).
    pub has_asset: bool,
    /// The metadata name (verified) or "Unverified asset" (unverified — the
    /// list's fixed title; the id stays below in `asset_id`).
    pub name: String,
    /// The full asset id (display hex).
    pub asset_id: String,
    /// The metadata status word for the badge: "Verified" or "Unverified".
    pub status: String,
    /// PLAN §6.8: the Send button is enabled only for a verified source.
    pub send_enabled: bool,
    /// The metadata is missing or unverified (the warning line and "Verify
    /// this asset"). P6-AS10: not simply `!send_enabled` — an owned asset
    /// with nothing to send, or not in a block yet, is not unverified.
    pub unverified: bool,
    /// P6-AS10: an owned asset that is not in a block yet (the badge).
    pub waiting: bool,
    /// The amount: in the asset's decimals when verified (for unique assets
    /// the unique count), raw base units otherwise.
    pub amount: String,
    /// The unit line under the amount: the name (plus " · N NFTs" for unique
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
    /// The address field's error (a `vm::messages` sentence), empty when ok.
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
    /// P6-X153: the wallet's first scan runs (Send is off and says why).
    pub first_scan: bool,
}

/// The detail screen's IPFS preview state (P5-A4-2, Fable 042): one per
/// selected asset — the `NeedsConsent` gate (the default, `ask` mode), the
/// fetch and the decode (off the Slint thread), or the error states.
#[derive(Clone, Debug, Default, PartialEq)]
struct PreviewState {
    /// The asset this state describes (a stale result for another asset is
    /// dropped on apply).
    asset_id: String,
    /// The state machine (Fable 042's five UI states + loading/declined).
    kind: PreviewKind,
    /// The consent sheet's gateway (the configured `ipfs_gateway`).
    gateway: String,
    /// The failed state's text (one `vm::messages` sentence; the raw error
    /// goes to the log).
    message: String,
    /// The decoded RGBA8 pixels (only in the image state; a GIF shows its
    /// first frame).
    image: Option<DecodedImage>,
}

/// One preview state (Fable 042).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PreviewKind {
    /// Nothing to show: no asset opened yet, or the consent was dismissed
    /// ("Not now" — the first-open pop-up does not re-pop this session).
    #[default]
    Hidden,
    /// A fetch is in flight (after a new open or "Allow previews").
    Loading,
    /// Previews are switched off (`ipfs_previews == off`): "Previews are
    /// off" + the settings link.
    Off,
    /// The consent sheet is up (`ipfs_previews == ask`, first open).
    Consent,
    /// A validated preview, decoded (RGBA8) off the Slint thread.
    Image,
    /// The creating tx's `referenceHash` is not a CID: "No preview".
    NotACid,
    /// The fetch/decode failed: the `vm::messages` sentence.
    Failed,
}

/// The decoded preview pixels (the `image` crate, S0 — a GIF decodes its
/// first frame).
#[derive(Clone, Debug, PartialEq)]
struct DecodedImage {
    /// The width in pixels (≤ 2048 — the service client's bound).
    width: u32,
    /// The height in pixels (≤ 2048).
    height: u32,
    /// The RGBA8 rows (width × height × 4 bytes).
    bytes: Vec<u8>,
}

/// The "Verify this asset" sheet's state (P5-FX-024b, Fable 024 item 2):
/// the one resolve the user asked for, run against the configured Electrum
/// server even with the fast path off — the explicit request is the consent
/// (PLAN §6.8).
#[derive(Clone, Debug, Default, PartialEq)]
struct VerifyState {
    /// The state word: "" (hidden), "open" (the sheet, consent text),
    /// "running" (the resolve is in flight) or "failed" (with `error`).
    state: String,
    /// The server that will be asked (the FIRST configured one; "" = none
    /// configured — the sheet says so and Verify is disabled).
    server: String,
    /// The failed state's text.
    error: String,
}

/// The detail screen's preview view (the VM formats; the screen binds).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewView {
    /// The state word the screen binds: "" (hidden), "loading", "off",
    /// "consent", "image", "no-preview" or "failed".
    pub state: String,
    /// The consent sheet's gateway (the configured `ipfs_gateway`).
    pub gateway: String,
    /// The failed state's text (the `Service` message).
    pub error: String,
    /// The decoded preview's width (0 outside the image state).
    pub width: u32,
    /// The decoded preview's height (0 outside the image state).
    pub height: u32,
    /// The decoded RGBA8 pixels (only in the image state).
    pub image: Option<Vec<u8>>,
}

/// The "Verify this asset" sheet's view (P5-FX-024b): the VM formats the
/// state word, the server it names and the failed text; the screen binds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VerifyView {
    /// The state word the screen binds: "" (hidden), "open", "running" or
    /// "failed".
    pub state: String,
    /// The server that will be asked ("": none configured — Verify is
    /// disabled and the sheet says so).
    pub server: String,
    /// The failed state's text.
    pub error: String,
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
    /// A `draft_asset_send` is in flight (the double-send guard, decision 2);
    /// P6-AS10: or a `draft_asset_mint` (one draft at a time on this page).
    send_in_flight: bool,
    // ── owned assets and minting (P6-AS10) ────────────────────────────────
    /// The assets this wallet owns (`Core::owned_assets`), held or not.
    owned: Vec<OwnedRow>,
    /// The wallet is synced to the tip (the app VM feeds it; Mint waits).
    synced: bool,
    /// P6-X153: the wallet's first scan runs ([`Self::set_first_scan`]).
    first_scan: bool,
    /// The last refused Mint press: the asset and the words under its button
    /// (gone with the next press, a new page, or fresh data).
    mint_refusal: Option<(String, String)>,
    /// The last owner block written to the global.
    last_owner: OwnerView,
    // ── the IPFS preview (P5-A4-2, Fable 042) ─────────────────────────────
    /// The preview state for the selected asset (a stale result for another
    /// asset is dropped on apply).
    preview: PreviewState,
    /// The last preview view written to the global (identical views are not
    /// re-written).
    last_preview: PreviewView,
    // ── "Verify this asset" (P5-FX-024b, Fable 024 item 2) ─────────────────
    /// The sheet's state for the selected asset.
    verify: VerifyState,
    /// The last sheet view written to the global (identical views are not
    /// re-written).
    last_verify: VerifyView,
    // ── the page's "Recent activity" (P6-X144) ──────────────────────────────
    /// The page's recent activity — this wallet's newest asset transactions
    /// (Core returns them newest first, capped at [`RECENT_LIMIT`]).
    recent: Vec<TxDetail>,
    /// The tip height at the read (the recent rows' badge confirmation-count
    /// reference; `None` = unknown — the rows show their plain status).
    recent_tip: Option<u32>,
    /// The last recent rows written to the global (identical views are not
    /// re-written).
    last_recent: Vec<ActivityRow>,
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
            owned: Vec::new(),
            synced: false,
            first_scan: false,
            mint_refusal: None,
            last_owner: OwnerView::default(),
            preview: PreviewState::default(),
            last_preview: PreviewView::default(),
            verify: VerifyState::default(),
            last_verify: VerifyView::default(),
            recent: Vec::new(),
            recent_tip: None,
            last_recent: Vec::new(),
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

    /// P6-X144: the page's "Recent activity" read (the node-less UI tests
    /// feed the same shape straight in): this wallet's newest asset
    /// transactions, newest first — capped at [`RECENT_LIMIT`] (Core caps
    /// the query; the cap is kept here too, so a longer feed can never
    /// overflow the section). `tip` is the tip height at the read (the rows'
    /// badge confirmation-count reference).
    pub fn set_recent(&mut self, rows: Vec<TxDetail>, tip: Option<u32>) {
        let mut rows = rows;
        rows.truncate(RECENT_LIMIT);
        self.recent = rows;
        self.recent_tip = tip;
    }

    /// P6-X144: the wallet locked — the page's recent rows are emptied (the
    /// same as the other pages: when locked, nothing is shown on screen).
    pub fn on_lock(&mut self) {
        self.recent.clear();
        self.recent_tip = None;
    }

    /// P6-AS10: the assets this wallet owns (`Core::owned_assets`). A change
    /// retires the last refusal (it may no longer hold).
    pub fn set_owned(&mut self, owned: Vec<OwnedRow>) {
        if self.owned != owned {
            self.owned = owned;
            self.mint_refusal = None;
        }
    }

    /// P6-X153: the wallet's first scan runs, so Core refuses the send
    /// (`CoreError::FirstScanPending`): Send is off and says why.
    pub fn set_first_scan(&mut self, on: bool) {
        self.first_scan = on;
    }

    /// P6-AS10: whether the wallet is synced to the tip (Mint waits for it).
    /// Returns whether that changed.
    pub fn set_synced(&mut self, synced: bool) -> bool {
        let changed = self.synced != synced;
        if changed {
            self.synced = synced;
            self.mint_refusal = None;
        }
        changed
    }

    /// P6-AS10: a Mint press on `asset_id` was refused; `message` shows under
    /// its button.
    pub fn set_mint_refusal(&mut self, asset_id: &str, message: String) {
        self.mint_refusal = Some((asset_id.to_owned(), message));
    }

    /// The owned asset `id`, when this wallet owns it.
    fn owned_row(&self, id: &str) -> Option<&OwnedRow> {
        self.owned.iter().find(|o| o.asset.asset_id == id)
    }

    /// The owned asset `id`'s name and metadata, once its metadata is
    /// verified (Core writes the verified row when the asset is in a block).
    fn owned_verified(&self, o: &OwnedRow) -> bool {
        self.sources.get(&o.asset.asset_id) == Some(&MetaSource::Verified)
    }

    /// P6-AS10: the selected asset's owner block (empty = not owned).
    #[must_use]
    pub fn owner_view(&self) -> OwnerView {
        let Some(o) = self.selected.as_deref().and_then(|id| self.owned_row(id)) else {
            return OwnerView::default();
        };
        let refusal = match &self.mint_refusal {
            Some((id, m)) if *id == o.asset.asset_id => m.as_str(),
            _ => "",
        };
        asset_mint::owner_view(
            o,
            &self.params(),
            self.synced,
            self.owned_verified(o),
            self.send_in_flight,
            refusal,
        )
    }

    /// P6-AS10: the Mint press — the asset to draft for, or `None` when the
    /// button is off. Takes the page's one-draft guard (the form and Mint
    /// freeze until the result lands).
    pub fn begin_mint(&mut self) -> Option<String> {
        if !self.owner_view().mint_enabled {
            return None;
        }
        self.mint_refusal = None;
        self.begin_send();
        self.selected.clone()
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

    /// The language changed: the next syncs write everything again (the
    /// kept views hold untranslated words too).
    pub fn forget_written(&mut self) {
        self.last_note = None;
        self.last_form = AssetFormView::default();
        self.last_preview = PreviewView::default();
        self.last_verify = VerifyView::default();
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
        self.mint_refusal = None; // P6-AS10: a new visit starts clean
        self.hide_note();
    }

    /// The list rows (Core's order preserved). P6-AS10: an owned asset is
    /// marked, and one the wallet holds none of follows the held rows.
    #[must_use]
    pub fn view(&self) -> Vec<AssetRowView> {
        let held = self.balances.iter().map(|b| {
            let mut row = row_view(b, self.sources.get(&b.asset_id).copied());
            row.yours = self.owned_row(&b.asset_id).is_some();
            row
        });
        let empty = self
            .owned
            .iter()
            .filter(|o| !self.balances.iter().any(|b| b.asset_id == o.asset.asset_id))
            .map(|o| self.owned_only_row(o));
        held.chain(empty).collect()
    }

    /// P6-X144: the page's "Recent activity" rows (newest first, capped at
    /// [`RECENT_LIMIT`]) in the shared [`home::Row`] shape Home and the
    /// Futures page bind — the same helpers (`format::status_badge`,
    /// [`super::futures::row_badge`], the relative time; no second
    /// formatter). The title is the asset's name (the held asset's metadata
    /// when this wallet holds it, else its short id — the Activity rows'
    /// rules; a create and a mint keep their own words); the amount at the
    /// right is what this wallet gained or lost of that asset.
    #[must_use]
    pub fn recent_rows(&self, now: i64) -> Vec<ActivityRow> {
        let times = format::time_settings();
        let tip = self.recent_tip;
        self.recent
            .iter()
            .map(|d| {
                let s = &d.summary;
                // The badge, date and status words, exactly as Home's and
                // Activity's rows have them.
                let sb = format::status_badge(
                    s.status,
                    s.height,
                    tip,
                    s.instant_locked,
                    s.reward.is_some(),
                );
                // The asset rows are not futures (a type-7 transaction
                // keeps the Future kind), so the badge has no lock to
                // count from.
                let rb = super::futures::row_badge(None, s.reward, tip, now);
                // Create and a mint keep their own words (the issue
                // kind's): the mint's name resolves against the held
                // assets' metadata (the short-id fallback is not a name —
                // the Activity rows' rule), at the held decimals.
                let (name, amount) = match &s.issue {
                    Some(IssueKind::Minted { asset_id, amount }) => (
                        self.held_meta_name(asset_id),
                        self.held_decimals(asset_id)
                            .zip(*amount)
                            .map(|(dec, n)| decimal_amount(n, dec)),
                    ),
                    _ => (
                        first_asset(d).as_deref().map(|id| self.asset_name(id)),
                        None,
                    ),
                };
                let title = format::row_title(s, name.as_deref(), amount.as_deref());
                // The amount at the right: what THIS wallet gained or lost
                // of the row's asset (the first one a transaction with
                // several carries — as the Activity rows do today), signed
                // like the activity rows' RTM nets (`+12.3` gained, `-5`
                // spent, `0` neutral) and at the asset's decimals when its
                // metadata is known, else empty. Asset amounts sit on the
                // 10^8 grid (ERRATA 2026-11-11, P5-A4-1b).
                let trailing = match first_asset(d) {
                    Some(id) => match asset_net(d, &id) {
                        Some(net) => match self.held_decimals(&id) {
                            Some(dec) => {
                                if net > 0 {
                                    format!("+{}", decimal_amount(net, dec))
                                } else {
                                    // zero → the neutral amount; negative →
                                    // decimal_amount's own `-` (it works on
                                    // unsigned_abs, so even i64::MIN is safe)
                                    decimal_amount(net, dec)
                                }
                            }
                            None => String::new(), // unknown decimals
                        },
                        None => String::new(), // checked arithmetic overflow
                    },
                    None => String::new(),
                };
                home::row_to_activity(home::Row {
                    badge: sb.badge,
                    badge_label: sb.label,
                    instant_locked: sb.instant_locked,
                    title,
                    subtitle: times.row_time(s.timestamp, now),
                    badge_kind: rb.kind.to_owned(),
                    badge_word: rb.word,
                    badge_unlocked: rb.unlocked,
                    badge_tip: rb.tip,
                    trailing,
                    txid: s.txid.to_display_hex(),
                })
            })
            .collect()
    }

    /// P6-X144: a recent row's asset display name: the held asset's metadata
    /// name when this wallet holds it, else its short id (the Activity
    /// rows' [`activity::AssetRef`] rules, `of` / `of_id`).
    fn asset_name(&self, id: &str) -> String {
        if let Some(b) = self.balances.iter().find(|b| b.asset_id == id) {
            return activity::AssetRef::of(b).name;
        }
        activity::AssetRef::of_id(id).name
    }

    /// P6-X144: the held asset `asset_id`'s METADATA name — `None` when the
    /// wallet does not hold it or its metadata is unresolved (a short id is
    /// not a name, the Activity rows' rule).
    fn held_meta_name(&self, asset_id: &str) -> Option<String> {
        let b = self.balances.iter().find(|b| b.asset_id == asset_id)?;
        let ref_ = activity::AssetRef::of(b);
        ref_.meta_name().map(ToOwned::to_owned)
    }

    /// P6-X144: the held asset `asset_id`'s decimals, when its metadata is
    /// known (`None` = unknown — the row shows no amount).
    fn held_decimals(&self, asset_id: &str) -> Option<u8> {
        self.balances
            .iter()
            .find(|b| b.asset_id == asset_id)
            .and_then(|b| b.meta.as_ref())
            .map(|m| m.decimals)
    }

    /// P6-AS10: the row of an owned asset the wallet holds none of. Its name
    /// is from this wallet's own creating transaction, so it shows before
    /// the metadata is verified too.
    fn owned_only_row(&self, o: &OwnedRow) -> AssetRowView {
        let a = &o.asset;
        let unverified = a.created_confirmed && !self.owned_verified(o);
        AssetRowView {
            asset_id: a.asset_id.clone(),
            name: a.name.clone(),
            caption: if a.created_confirmed {
                String::new()
            } else {
                crate::i18n::tr(asset_mint::WAITING_ROW).into_owned()
            },
            amount: format!("0 {}", a.name),
            status: crate::i18n::tr(if unverified { "Unverified" } else { "Verified" })
                .into_owned(),
            unverified,
            yours: true,
        }
    }

    /// P6-AS10: the page of an owned asset the wallet holds none of.
    fn owned_only_detail(&self, o: &OwnedRow) -> AssetDetailView {
        let a = &o.asset;
        let unverified = a.created_confirmed && !self.owned_verified(o);
        AssetDetailView {
            has_asset: true,
            name: a.name.clone(),
            asset_id: a.asset_id.clone(),
            status: crate::i18n::tr(if !a.created_confirmed {
                asset_mint::WAITING_ROW
            } else if unverified {
                "Unverified"
            } else {
                "Verified"
            })
            .into_owned(),
            send_enabled: false,
            unverified,
            waiting: !a.created_confirmed,
            amount: "0".to_owned(),
            unit: a.name.clone(),
            decimals: a.decimals.to_string(),
            ranges: String::new(),
            is_unique: false,
        }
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
            // P6-AS10: an asset this wallet owns and holds none of.
            return self
                .selected
                .as_deref()
                .and_then(|id| self.owned_row(id))
                .map(|o| self.owned_only_detail(o))
                .unwrap_or_default();
        };
        let source = self.sources.get(&b.asset_id).copied();
        let (status, verified) = status_of(b.meta.as_ref(), source);
        if let (true, Some(m)) = (verified, b.meta.as_ref()) {
            let unit = if m.unique {
                // P5-V-F3 N4: " · 1 NFT" singular / " · N NFTs" plural.
                format!("{} · {}", m.name, nft_count(unique_count(&b.unique_ids)))
            } else {
                m.name.clone()
            };
            return AssetDetailView {
                has_asset: true,
                name: m.name.clone(),
                asset_id: b.asset_id.clone(),
                status,
                send_enabled: true,
                unverified: false,
                waiting: false,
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
        // "Unverified asset" (the list's fixed title — the id stays in the
        // sub-line, P6-X68), raw base units, sending disabled (PLAN §6.8).
        AssetDetailView {
            has_asset: true,
            name: crate::i18n::tr("Unverified asset").into_owned(),
            asset_id: b.asset_id.clone(),
            status,
            send_enabled: false,
            unverified: true,
            waiting: false,
            amount: grouped_i64(b.balance),
            unit: String::new(),
            decimals: String::new(),
            ranges: String::new(),
            is_unique: false,
        }
    }

    /// A detail open (a row tap): start the preview for the asset (Fable
    /// 042). Returns whether a fetch must be issued: a first open of the
    /// asset, or a repeat open whose state is not yet settled — an image is
    /// KEPT (no re-fetch on every tap), and a dismissed consent ("Not now")
    /// stays down for the session (the `NeedsConsent` doc's "first-open
    /// consent pop-up"; the next real fetch happens when the user Allows —
    /// which flips the setting to `on`).
    pub fn begin_preview(&mut self, asset_id: &str) -> bool {
        // P6-AS10: nothing to look up before the creating tx is in a block.
        if self
            .owned_row(asset_id)
            .is_some_and(|o| !o.asset.created_confirmed)
        {
            self.preview = PreviewState::default();
            return false;
        }
        if self.preview.asset_id == asset_id {
            return !matches!(self.preview.kind, PreviewKind::Image | PreviewKind::Hidden);
        }
        self.preview = PreviewState {
            asset_id: asset_id.to_owned(),
            kind: PreviewKind::Loading,
            ..PreviewState::default()
        };
        true
    }

    /// A preview pipeline result landed (the `VmResult::AssetPreview` path;
    /// the headless UI tests call this directly through their door fake).
    /// A result for a different asset than the selected one is dropped
    /// (a stale fetch).
    pub fn apply_preview(&mut self, asset_id: String, outcome: PreviewOutcome) {
        if self.selected.as_deref() != Some(asset_id.as_str()) {
            return;
        }
        match outcome {
            PreviewOutcome::Disabled => {
                self.preview.kind = PreviewKind::Off;
                self.preview.image = None;
            }
            PreviewOutcome::NeedsConsent { gateway } => {
                self.preview.kind = PreviewKind::Consent;
                self.preview.gateway = gateway;
                self.preview.image = None;
            }
            PreviewOutcome::Image {
                width,
                height,
                bytes,
            } => {
                self.preview.kind = PreviewKind::Image;
                self.preview.image = Some(DecodedImage {
                    width,
                    height,
                    bytes,
                });
            }
            PreviewOutcome::NotACid => {
                self.preview.kind = PreviewKind::NotACid;
                self.preview.image = None;
            }
            PreviewOutcome::Failed { message } => {
                self.preview.kind = PreviewKind::Failed;
                self.preview.message = message;
                self.preview.image = None;
            }
        }
    }

    /// The consent sheet's "Allow previews": the setting flips to `on`
    /// (through the door) and the fetch is about to run — show loading.
    pub fn begin_preview_fetch(&mut self) {
        if self.selected.is_some() {
            self.preview.kind = PreviewKind::Loading;
        }
    }

    /// The consent sheet's "Not now": the sheet closes and does not re-pop
    /// for the session (the first-open pop-up); the setting stays `ask`.
    pub fn dismiss_consent(&mut self) {
        if self.preview.kind == PreviewKind::Consent {
            self.preview.kind = PreviewKind::Hidden;
        }
    }

    /// The preview view for the selected asset (the screen binds the state
    /// word, the consent gateway, the failed text and the image).
    #[must_use]
    pub fn preview_view(&self) -> PreviewView {
        let (state, width, height) = match self.preview.kind {
            PreviewKind::Hidden => ("", 0, 0),
            PreviewKind::Loading => ("loading", 0, 0),
            PreviewKind::Off => ("off", 0, 0),
            PreviewKind::Consent => ("consent", 0, 0),
            PreviewKind::Image => {
                let Some(img) = self.preview.image.as_ref() else {
                    return PreviewView {
                        state: "loading".into(),
                        ..PreviewView::default()
                    };
                };
                ("image", img.width, img.height)
            }
            PreviewKind::NotACid => ("no-preview", 0, 0),
            PreviewKind::Failed => ("failed", 0, 0),
        };
        PreviewView {
            state: state.into(),
            gateway: self.preview.gateway.clone(),
            error: self.preview.message.clone(),
            width,
            height,
            image: self.preview.image.as_ref().map(|img| img.bytes.clone()),
        }
    }

    /// The "Verify this asset" sheet's view (the screen binds the state
    /// word, the server it names and the failed text).
    #[must_use]
    pub fn verify_view(&self) -> VerifyView {
        VerifyView {
            state: self.verify.state.clone(),
            server: self.verify.server.clone(),
            error: self.verify.error.clone(),
        }
    }

    /// The "Verify this asset" tap: the configured servers come from the
    /// loaded `gui.toml` (mirrored into the settings VM at bootstrap); the
    /// sheet opens naming the first one (or says none is configured, with
    /// Verify disabled).
    pub fn begin_verify_open(&mut self, servers: Vec<String>) {
        if self.selected.is_none() {
            return;
        }
        self.verify.server = servers.into_iter().next().unwrap_or_default();
        self.verify.error = String::new();
        self.verify.state = "open".into();
    }

    /// The "Verify" tap: the resolve is in flight (the sheet shows the
    /// asking state; the buttons stay disabled until the result lands).
    pub fn begin_verify_run(&mut self) {
        if self.verify.state == "open" {
            self.verify.state = "running".into();
            self.verify.error = String::new();
        }
    }

    /// The "Cancel" tap: the sheet closes and no resolve is issued.
    pub fn close_verify(&mut self) {
        self.verify = VerifyState::default();
    }

    /// A resolve result landed (`wire_asset_verify`'s
    /// `invoke_from_event_loop` body). A Verified row closes the sheet,
    /// flips the source and unblocks the send gate; anything else keeps
    /// the sheet up in the failed state (sending stays disabled — an
    /// unverified metadata never enables Send, PLAN §6.8).
    pub fn apply_verify_result(&mut self, asset_id: &str, outcome: ResolveOutcome) {
        let Some(id) = self.selected.as_deref() else {
            return;
        };
        if id != asset_id {
            // A stale result for another asset: dropped.
            return;
        }
        match outcome {
            ResolveOutcome::Resolved { source, meta } => {
                // A verified row is never downgraded; the monotone rank
                // keeps a stronger source if one was already cached.
                if source.rank() >= self.sources.get(id).copied().map_or(0, |s| s.rank()) {
                    self.sources.insert(id.to_owned(), source);
                    // The resolved metadata lands on the selected balance
                    // (a raw row carries none — the row keeps its old
                    // shape). A Verified resolve is what flips Send on.
                    if let Some(m) = meta
                        && let Some(b) = self.balances.iter_mut().find(|b| b.asset_id == id)
                    {
                        b.meta = Some(m);
                    }
                }
                if source == MetaSource::Verified {
                    self.verify = VerifyState::default();
                } else {
                    self.verify.state = "failed".into();
                    self.verify.error = messages::asset_not_verified(source).into_owned();
                }
            }
            ResolveOutcome::Failed { message } => {
                self.verify.state = "failed".into();
                self.verify.error = message;
            }
        }
    }

    /// The wallet's chain (from `AppVm::set_gui_settings`): address parsing
    /// validates against the chain's address params.
    pub fn set_chain(&mut self, chain: Chain) {
        self.chain = chain;
    }

    /// The chain's address params (address validation).
    pub(crate) fn params(&self) -> Params {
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
        self.address_error = messages::address_error(&self.address, &self.params())
            .unwrap_or_default()
            .to_owned();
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
            crate::i18n::tr("The amount must be greater than 0").into_owned()
        } else if base > b.balance {
            crate::i18n::tr_args(
                "Exceeds the held amount ({})",
                &[decimal_amount(b.balance, m.decimals).as_str()],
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
        if self.send_in_flight || self.first_scan {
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
            // Validate arithmetically (the keystroke path already did this),
            // then expand the ranges into their ids for the request only.
            let pairs = parse_unique_selection(&self.unique, &b.unique_ids).ok()?;
            let ids = expand_unique_ranges(&pairs);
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
            first_scan: self.first_scan,
        }
    }
}

impl Default for AssetsVm {
    fn default() -> Self {
        Self::new()
    }
}

/// One list row (decision 1): verified → the metadata name (a sub-asset
/// arrives `ROOT|sub`) as the title, the amount with its ticker, and the ID
/// ranges as the caption; unverified (metadata `None` or the source not
/// `Verified`) → the title "Unverified asset", the short id + the
/// disabled-sending sentence as the caption, raw base units with "units" and
/// the Unverified badge word (PLAN §6.8, Fable 041 — sending stays disabled;
/// the row shape is ui-design-pass part 2).
pub fn row_view(balance: &AssetBalance, source: Option<MetaSource>) -> AssetRowView {
    // PLAN §6.8: verified = the metadata is resolved AND from a Verified
    // source — otherwise the row is labelled unverified.
    if let (true, Some(m)) = (source == Some(MetaSource::Verified), balance.meta.as_ref()) {
        return AssetRowView {
            asset_id: balance.asset_id.clone(),
            name: m.name.clone(),
            caption: if m.unique {
                ranges_text(&balance.unique_ids)
            } else {
                String::new()
            },
            // The amount carries the ticker (ui-design-pass part 2).
            amount: format!("{} {}", decimal_amount(balance.balance, m.decimals), m.name),
            status: crate::i18n::tr("Verified").into_owned(),
            unverified: false,
            yours: false, // P6-AS10: `AssetsVm::view` knows
        };
    }
    let short = short_id(&balance.asset_id);
    AssetRowView {
        asset_id: balance.asset_id.clone(),
        name: crate::i18n::tr("Unverified asset").into_owned(),
        // The sentence that used to sit in the badge is the caption now
        // (ui-design-pass part 2); the badge says only the status word.
        caption: crate::i18n::tr_args(
            "{} · metadata unverified — sending disabled",
            &[short.as_str()],
        ),
        // Unverified rows show raw base units, suffixed "units".
        amount: format!("{} units", grouped_i64(balance.balance)),
        status: crate::i18n::tr("Unverified").into_owned(),
        unverified: true,
        yours: false,
    }
}

/// The metadata status word + the verified flag (PLAN §6.8): only a `Verified`
/// source with resolved metadata allows sending. Every unverified shape says
/// the same word as the list badge ("Unverified" — the Raw/no-metadata split
/// was the detail-only "No metadata" wording, P6-X68).
fn status_of(meta: Option<&AssetMeta>, source: Option<MetaSource>) -> (String, bool) {
    let verified = meta.is_some() && source == Some(MetaSource::Verified);
    let status = match source {
        Some(MetaSource::Unverified) => "Unverified",
        Some(MetaSource::Raw) | None => "Unverified",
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
    (crate::i18n::tr(status).into_owned(), verified)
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
    let sign = if base < 0 { "-" } else { "" };
    // `unsigned_abs`: `i64::MIN` has no positive i64 (P6-V30).
    let mag = rl_core::amount::format_units(base.unsigned_abs(), decimals, true);
    format!("{sign}{mag}")
}

/// P6-X144: the first asset a transaction moved — its legs in order
/// (outputs first, then inputs), the first one carrying asset transfer data:
/// a transaction with several assets keeps the first, as the Activity rows
/// do today.
#[must_use]
pub fn first_asset(tx: &TxDetail) -> Option<String> {
    tx.outputs
        .iter()
        .chain(tx.inputs.iter())
        .find_map(|leg| leg.asset.as_ref().map(|a| a.asset_id.clone()))
}

/// P6-X144: what THIS wallet gained or lost of `asset_id` in the
/// transaction: the sum of its own outputs that carry it minus the sum of
/// its own inputs that do (a foreign leg never counts — "own change only").
/// Checked arithmetic all the way (rule 5: chain data — a wrong one overflows
/// and the row shows no amount): `None` = overflow.
#[must_use]
pub fn asset_net(tx: &TxDetail, asset_id: &str) -> Option<i64> {
    let mut net = 0_i64;
    for leg in &tx.outputs {
        let Some(a) = leg.asset.as_ref() else {
            continue;
        };
        if a.asset_id == asset_id && leg.is_ours {
            net = net.checked_add(a.amount)?;
        }
    }
    for leg in &tx.inputs {
        let Some(a) = leg.asset.as_ref() else {
            continue;
        };
        if a.asset_id == asset_id && leg.is_ours {
            net = net.checked_sub(a.amount)?;
        }
    }
    Some(net)
}

/// A signed base-unit count, digit-grouped (raw units for an unverified row).
#[must_use]
pub fn grouped_i64(n: i64) -> String {
    let sign = if n < 0 { "-" } else { "" };
    format!("{sign}{}", format::group_digits(n.unsigned_abs()))
}

/// Parse a fungible amount typed in the asset's decimals (0–8) into base
/// units (`"12.5"` at 2 → `1_250_000_000`): `rl_core::amount`'s one rule
/// (P6-V30: `".5"` too), no more than `decimals` fractional places (the step
/// rule falls out of it), a value that fits an `i64`. Everything else is a
/// typed error (rule 5: never a panic on user text).
pub fn parse_asset_amount_to_base(s: &str, decimals: u8) -> Result<i64, String> {
    rl_core::amount::parse_i64(s, decimals).map_err(AmountProblem::of)
}

/// One token of the unique-ID selection: `"5"` (one id) or `"7-9"` (the run
/// `7..=9`). Digit-only, `start <= end`.
fn unique_token(tok: &str) -> Result<(u64, u64), String> {
    let digits64 = |t: &str| {
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
            return Err(messages::UNIQUE_ID_FORMAT.to_owned());
        }
        t.parse::<u64>()
            .map_err(|_| messages::UNIQUE_ID_TOO_LARGE.to_owned())
    };
    match tok.split_once('-') {
        Some((a, b)) => {
            let lo = digits64(a)?;
            let hi = digits64(b)?;
            if lo > hi {
                return Err(messages::UNIQUE_RANGE_ORDER.to_owned());
            }
            Ok((lo, hi))
        }
        None => {
            let v = digits64(tok)?;
            Ok((v, v))
        }
    }
}

/// The first id in `[lo, hi]` (inclusive) that the held `[start, end)` ranges
/// (the flat pairs from `Core::assets`, end exclusive, ascending and disjoint)
/// do not cover — the leftmost uncovered id, or `hi + 1` when every id in the
/// interval is held. Walks the held ranges once (a handful of comparisons even
/// for a 100k-id run) instead of testing each id.
fn first_unheld(held: &[u64], lo: u64, hi: u64) -> u64 {
    let mut covered = lo; // the first id still needing coverage
    let mut i = 0;
    while i + 1 < held.len() {
        let (start, end) = (held[i], held[i + 1]);
        if start <= covered && end > covered {
            covered = end; // extend the covered prefix
            if covered > hi {
                return hi + 1; // fully covered
            }
        } else if start > covered {
            return covered; // a gap: the next range starts past the uncovered id
        }
        i += 2;
    }
    if covered > hi { hi + 1 } else { covered }
}

/// Parse and validate the unique-ID selection (decision 2: `"5, 7-9"`)
/// AGAINST THE HELD `[start, end)` RANGES ARITHMETICALLY: every id in each
/// token's range must be held, and no id may appear in two tokens (an overlap
/// is a local error — Core would reject the same ids in one tx anyway).
/// Returns the token ranges collapsed and sorted by start (each `[lo, hi]`
/// inclusive) — NOT the expanded ids. The expansion happens only in
/// `build_asset_request`, so a 100k-id run typed as `0-99999` validates in a
/// handful of range comparisons rather than a 100k-element loop (`set_unique`
/// runs this on every keystroke).
pub fn parse_unique_selection(s: &str, held: &[u64]) -> Result<Vec<(u64, u64)>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(crate::i18n::tr("No unique IDs").into_owned());
    }
    let mut pairs: Vec<(u64, u64)> = Vec::new();
    for tok in s.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue; // a trailing comma is not an error
        }
        let (lo, hi) = unique_token(t)?;
        let miss = first_unheld(held, lo, hi);
        if miss <= hi {
            return Err(crate::i18n::tr_args(
                "#{} is not held",
                &[miss.to_string().as_str()],
            ));
        }
        pairs.push((lo, hi));
    }
    if pairs.is_empty() {
        return Err(crate::i18n::tr("No unique IDs").into_owned());
    }
    // Sorted by start; an overlap between two tokens is a duplicate id.
    pairs.sort_by_key(|&(lo, _)| lo);
    let mut last_hi: u64 = 0;
    let mut first_seen = true;
    for (lo, hi) in &pairs {
        if !first_seen && *lo <= last_hi {
            return Err(crate::i18n::tr_args(
                "#{} is listed twice",
                &[lo.to_string().as_str()],
            ));
        }
        last_hi = *hi;
        first_seen = false;
    }
    Ok(pairs)
}

/// Expand a validated selection's `[lo, hi]` ranges into their individual ids
/// (the pairs arrive sorted by start, each held exactly once). Only called
/// from `build_asset_request`, after `parse_unique_selection` has checked the
/// ranges against the held ids.
fn expand_unique_ranges(pairs: &[(u64, u64)]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for &(lo, hi) in pairs {
        for id in lo..=hi {
            out.push(id);
        }
    }
    out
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

/// The unique-count text for a unit line (P5-V-F3 N4): "1 NFT" singular,
/// "N NFTs" plural, grouped digits ("101 NFTs").
#[must_use]
pub fn nft_count(count: u64) -> String {
    let n = format::group_digits(count);
    if count == 1 {
        format!("{n} NFT")
    } else {
        format!("{n} NFTs")
    }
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
pub fn sync_to_global(app: &App, vm: &mut AssetsVm, now: i64) {
    let note = vm.note_text();
    let rows = vm.view();
    // P6-X144: the page's "Recent activity" section (no rows = no section —
    // the global's array stays empty and the screen shows nothing for it).
    let recent = vm.recent_rows(now);
    if rows == vm.last_view && Some(note) == vm.last_note && recent == vm.last_recent {
        return;
    }
    let g = app.global::<AssetsGlobal>();
    g.set_rows(rows_model(&rows));
    g.set_note(crate::i18n::tr_dyn(note).into());
    g.set_recent(ModelRc::new(VecModel::from(recent.clone())));
    vm.last_view = rows;
    vm.last_note = Some(note);
    vm.last_recent = recent;
}

/// Write the `AssetDetail` global from the VM state (the selected asset's
/// detail PLUS the send form's state — the errors, the amount/unique field
/// swap and the Send button; P5-A4-1b — PLUS the IPFS preview's state, the
/// consent gateway, the failed text and the decoded image; P5-A4-2). An
/// identical view is not re-written.
pub fn sync_detail_to_global(app: &App, vm: &mut AssetsVm) {
    let v = vm.detail_view();
    let f = vm.form_view();
    let p = vm.preview_view();
    let vf = vm.verify_view();
    let o = vm.owner_view();
    if v == vm.last_detail
        && f == vm.last_form
        && p == vm.last_preview
        && vf == vm.last_verify
        && o == vm.last_owner
    {
        return;
    }
    let g = app.global::<AssetDetailGlobal>();
    g.set_has_asset(v.has_asset);
    g.set_name(v.name.clone().into());
    g.set_asset_id(v.asset_id.clone().into());
    g.set_status(v.status.clone().into());
    g.set_send_enabled(v.send_enabled);
    g.set_unverified(v.unverified);
    g.set_waiting(v.waiting);
    // The owner block (P6-AS10).
    g.set_owned(o.shown);
    g.set_minted(o.minted.clone().into());
    g.set_owner(o.owner.clone().into());
    g.set_target(o.target.clone().into());
    g.set_outside(o.outside.clone().into());
    g.set_mint_label(o.mint_label.clone().into());
    g.set_mint_enabled(o.mint_enabled);
    g.set_mint_line(o.line.clone().into());
    g.set_amount(v.amount.clone().into());
    g.set_unit(v.unit.clone().into());
    g.set_decimals(v.decimals.clone().into());
    g.set_ranges(v.ranges.clone().into());
    // The send form (P5-A4-1b): the field VALUES are never written back
    // (two-way bound user input — writing would stomp a half-typed value);
    // only the VM-side state is.
    g.set_address_error(crate::i18n::tr_dyn(&f.address_error).into());
    g.set_amount_error(crate::i18n::tr_dyn(&f.amount_error).into());
    g.set_unique_error(crate::i18n::tr_dyn(&f.unique_error).into());
    g.set_is_unique(f.is_unique);
    g.set_send_ready(f.send_ready);
    g.set_send_busy(f.send_busy);
    g.set_off_reason(super::messages::while_first_scan(
        f.first_scan,
        super::messages::FIRST_SCAN_PENDING,
    ));
    // The IPFS preview (P5-A4-2): the state word, the consent gateway, the
    // failed text and the decoded image (RGBA8, off-thread — pattern 18).
    g.set_preview_state(p.state.clone().into());
    g.set_preview_gateway(p.gateway.clone().into());
    g.set_preview_error(crate::i18n::tr_dyn(&p.error).into());
    g.set_preview_width(p.width as f32);
    g.set_preview_height(p.height as f32);
    // "Verify this asset" (P5-FX-024b): the sheet's state word, the server
    // it names and the failed text.
    let vf = vm.verify_view();
    g.set_verify_state(vf.state.clone().into());
    g.set_verify_server(vf.server.clone().into());
    g.set_verify_error(crate::i18n::tr_dyn(&vf.error).into());
    let image = match p.image.as_ref() {
        Some(bytes) => Image::from_rgba8(SharedPixelBuffer::clone_from_slice(
            bytes, p.width, p.height,
        )),
        None => Image::default(),
    };
    g.set_preview_image(image);
    vm.last_detail = v;
    vm.last_form = f;
    vm.last_preview = p;
    vm.last_verify = vf;
    vm.last_owner = o;
}

fn rows_model(rows: &[AssetRowView]) -> ModelRc<AssetRowGlobal> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|r| AssetRowGlobal {
                asset_id: SharedString::from(r.asset_id.as_str()),
                name: SharedString::from(r.name.as_str()),
                caption: SharedString::from(r.caption.as_str()),
                amount: SharedString::from(r.amount.as_str()),
                status: SharedString::from(r.status.as_str()),
                unverified: r.unverified,
                yours: r.yours,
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
                    // P6-X47 (P6-X31-d2 C1): a Next draft still out is
                    // older than this send — it lands stale, never on the
                    // sheet once this one is cancelled.
                    if let Some(send_vm) = &guard.send_vm {
                        send_vm
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .asset_send_started();
                    }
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
    // P6-AS10: Mint — the same guards as Send above, through the same sheet.
    let a = app.clone();
    let v = app_vm.clone();
    let r = review.clone();
    let d = Arc::clone(door);
    a.global::<AssetDetailGlobal>().on_mint_pressed(move || {
        let (asset_id, tx) = {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            let begun = guard.assets.begin_mint();
            guard.sync_asset_detail();
            let Some(asset_id) = begun else {
                return; // off (the line under the button says why)
            };
            if let Some(send_vm) = &guard.send_vm {
                send_vm
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .asset_send_started();
            }
            (asset_id, guard.results_sender())
        };
        r.lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin_issue(&asset_id);
        let id = asset_id.clone();
        d.draft_asset_mint(
            asset_id,
            Box::new(move |res| {
                let _ = tx.send(super::VmResult::MintDraft {
                    asset_id: id,
                    res: Box::new(res),
                });
            }),
        );
    });
}

/// Apply a `Core::draft_asset_send` result on the UI thread (the body of
/// [`wire_asset_send`]'s `invoke_from_event_loop`; the headless UI tests
/// call it directly with their door's result): success opens the shared
/// review sheet with the asset output (the SAME sheet + confirm path as
/// the send flow); a failure toasts and the form unfreezes (the sheet
/// stays closed).
///
/// P5-FX-010: this body no longer writes the sheet route itself — the
/// app VM's pump path (`AppVm::apply_asset_draft`) pushes `SendReview`
/// onto the ROUTER before calling it, and the pump's `sync_all` writes
/// route 10 from the stack (a direct write would be hidden early by a
/// later `sync_all`).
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
        }
        Err(e) => {
            assets.end_send();
            sync_detail_to_global(app, assets); // the form unfreezes
            app.set_toast_ticks(20);
            app.invoke_toast_show(send::confirm_error_message(&e).into());
        }
    }
}

// ---------------------------------------------------------------------------
// The IPFS preview (P5-A4-2, Fable 042): the consent gate, the fetch and
// the decode — the bytes are decoded with `image` (S0) on the Core runtime
// thread, NEVER the Slint thread (cookbook pattern 18); a GIF shows its
// first frame.

/// The outcome of one asset-preview pipeline run (`run_preview_pipeline`):
/// the settings gate, the fetch and the decode — everything that is NOT a
/// display-ready state is mapped here, so the VM never sees a `CoreError`.
#[derive(Clone, Debug, PartialEq)]
pub enum PreviewOutcome {
    /// Previews are switched off (`ipfs_previews == off`) — nothing was
    /// fetched, no network touched: "Previews are off" + the settings link.
    Disabled,
    /// Previews are in `ask` mode (the default): show the first-open
    /// consent sheet with the configured gateway; nothing was fetched.
    NeedsConsent { gateway: String },
    /// A validated preview (raster only, ≤ 2 MiB, ≤ 2048 px per side),
    /// already decoded to RGBA8 off the Slint thread (a GIF = first frame).
    Image {
        width: u32,
        height: u32,
        bytes: Vec<u8>,
    },
    /// The creating tx's `referenceHash` is not a CID: "No preview".
    NotACid,
    /// The fetch/decode failed: one `vm::messages` sentence (the raw error
    /// goes to the log).
    Failed { message: String },
}

/// One "Verify this asset" resolve's outcome (P5-FX-024b, Fable 024 item
/// 2): the row the ladder produced, or a display-ready failure text (the
/// typed errors — e.g. no server configured — map to their message; a
/// command-thread panic arrives as `CoreError::Other`).
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveOutcome {
    /// `resolve_asset` returned a row: its source is `Verified` (a
    /// proven payload — sending unblocks), `Unverified` or `Raw` (sending
    /// stays disabled).
    Resolved {
        /// The rung that produced the row.
        source: MetaSource,
        /// The row's metadata (`None` for a raw row): applied to the
        /// selected balance so a Verified resolve flips Send on.
        meta: Option<AssetMeta>,
    },
    /// The resolve failed: one `vm::messages` sentence for the sheet.
    Failed { message: String },
}

/// The `Core` door the asset detail screen uses: the IPFS preview (Fable
/// 042) and the one user-requested asset resolve (P5-FX-024b). Production
/// is [`AssetCoreDoor`] (the process `CoreHandle`); the UI tests inject a
/// fake (the card's "fake Core" pattern).
pub trait PreviewDoor: Send + Sync {
    /// Persist `ipfs_previews = On` (read-modify-write: every other
    /// settings field stays untouched); the result arrives through
    /// `on_done` (the GUI wraps it in `invoke_from_event_loop`).
    fn enable_previews(&self, on_done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>);
    /// One preview pipeline for one asset (settings gate → fetch → decode);
    /// the result arrives through `on_done` (never a `CoreError` — see
    /// [`PreviewOutcome`]).
    fn asset_preview(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(PreviewOutcome) + Send + 'static>,
    );
    /// One user-requested resolve (`Core::resolve_asset`) for one asset:
    /// it runs even with the Electrum fast path off — the explicit request
    /// is the consent (PLAN §6.8) — and is never automatic. The result
    /// arrives through `on_done`. The default reports unavailable so a
    /// test fake that only implements the preview still compiles.
    fn resolve_asset(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(ResolveOutcome) + Send + 'static>,
    ) {
        let _ = asset_id;
        on_done(ResolveOutcome::Failed {
            message: "no resolve door is wired".into(),
        });
    }
}

/// The production door: the process [`CoreHandle`] (PLAN §7.4 — the only
/// path the UI has into `Core`). Both calls run on the Core runtime thread.
#[derive(Clone)]
pub struct AssetCoreDoor {
    handle: CoreHandle,
}

impl AssetCoreDoor {
    /// Wrap a started handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self { handle }
    }
}

/// Flatten a `CoreHandle::call` transport result (`mod.rs`'s
/// `flatten_result` pattern — the inner error is the real one).
fn flatten_preview_result(res: Result<Result<(), CoreError>, CoreError>) -> Result<(), CoreError> {
    match res {
        Ok(inner) => inner,
        Err(e) => Err(e),
    }
}

impl PreviewDoor for AssetCoreDoor {
    fn enable_previews(&self, on_done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>) {
        self.handle.call(
            move |core, rt| {
                let mut s = rt.block_on(core.settings())?;
                s.services.ipfs_previews = IpfsPreviews::On;
                rt.block_on(core.set_settings(s))
            },
            move |res| on_done(flatten_preview_result(res)),
        );
    }

    fn asset_preview(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(PreviewOutcome) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| run_preview_pipeline(core, rt, &asset_id),
            move |res| {
                // The pipeline maps every expected error; only a command-
                // thread panic (CoreError::Other) escapes as Err.
                on_done(match res {
                    Ok(outcome) => outcome,
                    Err(e) => PreviewOutcome::Failed {
                        message: messages::preview_failed(&e).into_owned(),
                    },
                })
            },
        );
    }

    fn resolve_asset(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(ResolveOutcome) + Send + 'static>,
    ) {
        self.handle.call(
            // Synchronous: `Core::resolve_asset` drives its own runtime
            // (the user-requested resolve — it runs even with the Electrum
            // fast path off, the request being the consent).
            move |core, _rt| core.resolve_asset(&asset_id),
            move |res| {
                on_done(match res {
                    Ok(Ok(meta)) => ResolveOutcome::Resolved {
                        source: meta.source,
                        meta: meta.meta(),
                    },
                    Ok(Err(e)) | Err(e) => ResolveOutcome::Failed {
                        message: messages::asset_verify_failed(&e).into_owned(),
                    },
                })
            },
        );
    }
}

/// The preview pipeline on the Core runtime thread (the door's closure
/// body): the settings gate — off → [`PreviewOutcome::Disabled`], ask →
/// [`PreviewOutcome::NeedsConsent`] with the configured gateway (before any
/// network) — then the fetch (`Core::asset_preview`); for an image the
/// decode runs HERE (never the Slint thread, pattern 18), a GIF yielding
/// its first frame. Every error maps to a display-ready outcome (AGENTS.md
/// rule 5: no panic on network/disk data).
pub fn run_preview_pipeline(core: &Core, rt: &Runtime, asset_id: &str) -> PreviewOutcome {
    match rt.block_on(core.asset_preview(asset_id)) {
        Ok(PreviewResult::Disabled) => PreviewOutcome::Disabled,
        Ok(PreviewResult::NeedsConsent) => {
            // The gateway for the consent text (a settings read failure
            // leaves the sheet showing a placeholder, not a crash).
            let gateway = match rt.block_on(core.settings()) {
                Ok(s) => s.services.ipfs_gateway,
                Err(e) => messages::gateway_unknown(&e),
            };
            PreviewOutcome::NeedsConsent { gateway }
        }
        Ok(PreviewResult::Image(img)) => match decode_preview(&img.bytes) {
            Ok((width, height, bytes)) => PreviewOutcome::Image {
                width,
                height,
                bytes,
            },
            Err(e) => PreviewOutcome::Failed { message: e },
        },
        Err(CoreError::NotACid(_)) => PreviewOutcome::NotACid,
        Err(e) => PreviewOutcome::Failed {
            message: messages::preview_failed(&e).into_owned(),
        },
    }
}

/// Decode preview bytes to RGBA8 with the `image` crate (S0): the service
/// client already validated them (raster only, ≤ 2 MiB, ≤ 2048 px per side),
/// and a GIF yields its first frame (`to_rgba8`). Runs on the Core runtime
/// thread — never the Slint thread (pattern 18).
fn decode_preview(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| messages::preview_not_an_image(&e))?;
    let rgba = decoded.to_rgba8();
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}

/// Wire the detail screen's preview (P5-A4-2, Fable 042): the consent
/// sheet's buttons and the "off" state's settings link. "Allow previews"
/// persists `ipfs_previews = On` (the door's read-modify-write) and then
/// issues the fetch for the selected asset; the result lands on the UI
/// thread through the SAME result channel as the asset draft (the
/// `VmResult::AssetPreview` path). "Not now" dismisses the sheet (no
/// re-pop this session). The settings link navigates to the Settings root.
///
/// P5-FX-024b: the "Verify this asset" sheet is wired here too (the same
/// door — the trait gained the resolve methods): "Verify this asset"
/// opens it naming the first configured server (or saying none is);
/// "Verify" runs the one user-requested resolve (`Core::resolve_asset` —
/// it runs even with the Electrum fast path off, the request being the
/// consent); "Cancel" closes without a call. A Verified result flips the
/// source and unblocks Send; the row badges re-sync as well.
///
/// Production calls this from `main` beside `wire_asset_send`; the headless
/// UI tests call it with a fake door and drive the callbacks by hand (no
/// event loop).
pub fn wire_asset_preview(
    app: &Rc<App>,
    app_vm: &Rc<std::sync::Mutex<AppVm>>,
    door: &Arc<dyn PreviewDoor>,
) {
    let a = app.clone();
    let v = app_vm.clone();
    let d = Arc::clone(door);
    a.global::<AssetDetailGlobal>().on_preview_allow(move || {
        let (id, tx) = {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            let Some(id) = guard.assets.selected().map(str::to_owned) else {
                return;
            };
            guard.assets.begin_preview_fetch();
            // The consent sheet comes down and the loading state shows
            // immediately (before the fetch result lands).
            guard.sync_asset_detail();
            let tx = guard.results_sender();
            (id, tx)
        };
        let d2 = Arc::clone(&d);
        d.enable_previews(Box::new(move |res| match res {
            Ok(()) => {
                d2.asset_preview(
                    id.clone(),
                    Box::new(move |outcome| {
                        let _ = tx.send(super::VmResult::AssetPreview {
                            asset_id: id,
                            outcome,
                        });
                    }),
                );
            }
            Err(e) => {
                let _ = tx.send(super::VmResult::AssetPreview {
                    asset_id: id,
                    outcome: PreviewOutcome::Failed {
                        message: messages::previews_not_turned_on(&e).into_owned(),
                    },
                });
            }
        }));
    });
    let a = app.clone();
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>().on_preview_not_now(move || {
        super::with_vm(&v, |vm| {
            vm.assets.dismiss_consent();
            vm.sync_asset_detail();
        });
    });
    let a = app.clone();
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>()
        .on_preview_open_settings(move || {
            super::with_vm(&v, |vm| vm.navigate(Screen::Settings));
        });

    // ── "Verify this asset" (P5-FX-024b, Fable 024 item 2) ─────────────────
    // The button tap: open the sheet naming the first configured server
    // (the loaded `gui.toml`, mirrored into the settings VM at bootstrap) —
    // or saying none is configured (Verify stays disabled). Everything is
    // on the UI thread: no door call, no hop.
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>().on_verify_opened(move || {
        super::with_vm(&v, |vm| {
            if vm.assets.selected().is_none() {
                return;
            }
            let servers = vm
                .settings()
                .gui()
                .map(|g| g.electrum_servers.clone())
                .unwrap_or_default();
            vm.assets.begin_verify_open(servers);
            vm.sync_asset_detail();
        });
    });
    // The "Verify" tap: issue the ONE resolve the user asked for. It runs
    // only from the open sheet (Verify is disabled otherwise); the result
    // lands on the UI thread through the result channel (an `Rc<AppVm>` is
    // not `Send`) and applies to the still-selected asset.
    let a = app.clone();
    let v = app_vm.clone();
    let d = Arc::clone(door);
    a.global::<AssetDetailGlobal>().on_verify_run(move || {
        let (id, tx) = {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            let Some(id) = guard.assets.selected().map(str::to_owned) else {
                return;
            };
            if guard.assets.verify_view().state != "open" {
                // Defensive: the button is disabled outside the open sheet.
                return;
            }
            guard.assets.begin_verify_run();
            guard.sync_asset_detail();
            let tx = guard.results_sender();
            (id, tx)
        };
        d.resolve_asset(
            id.clone(),
            Box::new(move |outcome| {
                let _ = tx.send(super::VmResult::AssetVerify {
                    asset_id: id,
                    outcome,
                });
            }),
        );
    });
    // The "Cancel" tap: the sheet closes; no resolve is issued.
    let v = app_vm.clone();
    a.global::<AssetDetailGlobal>().on_verify_cancel(move || {
        super::with_vm(&v, |vm| {
            vm.assets.close_verify();
            vm.sync_asset_detail();
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    // P6-X144: the recent-section amount tests build `TxDetail` legs
    // directly (the fake Core's pages do not).
    use rl_core::api::{ScriptView, TxStatus, TxSummary};
    use rl_core::{AssetTransfer, Txid};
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

    /// P6-V30 (finding 068 item 1): the smallest i64 has no positive twin;
    /// `i64::abs` panicked on it in a debug build. Every digit shows.
    #[test]
    fn the_smallest_i64_formats_without_a_panic() {
        assert_eq!(decimal_amount(i64::MIN, 8), "-92,233,720,368.54775808");
        assert_eq!(grouped_i64(i64::MIN), "-9,223,372,036,854,775,808");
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

    // ── parse_unique_selection (P5-FX-021: arithmetic, no per-keystroke expansion) ──

    /// Held: `[0, 100, 150, 151]` → the ranges #0–#99 and #150.
    fn held_unique() -> [u64; 4] {
        [0, 100, 150, 151]
    }

    #[test]
    fn parse_unique_selection_validates_ranges_arithmetically() {
        let held = held_unique();
        // A range fully inside a held run + a single held id, sorted by start.
        assert_eq!(
            parse_unique_selection("0-1, 150", &held).unwrap(),
            vec![(0, 1), (150, 150)],
            "the token ranges come back collapsed and sorted"
        );
        // Out of order still validates (sorted on the way out).
        assert_eq!(
            parse_unique_selection("150, 0-1", &held).unwrap(),
            vec![(0, 1), (150, 150)]
        );
    }

    #[test]
    fn parse_unique_selection_reports_the_leftmost_unheld_id() {
        let held = held_unique();
        // A range runs off the held run: #100 is the first missing id.
        assert_eq!(
            parse_unique_selection("99-101", &held).unwrap_err(),
            "#100 is not held"
        );
        // A single missing id.
        assert_eq!(
            parse_unique_selection("120", &held).unwrap_err(),
            "#120 is not held"
        );
        // A range entirely in a gap.
        assert_eq!(
            parse_unique_selection("200-205", &held).unwrap_err(),
            "#200 is not held"
        );
    }

    #[test]
    fn parse_unique_selection_rejects_duplicate_ids_across_tokens() {
        let held = held_unique();
        // The same id twice.
        assert_eq!(
            parse_unique_selection("5, 5", &held).unwrap_err(),
            "#5 is listed twice"
        );
        // Two ranges overlap (#6 in both).
        assert_eq!(
            parse_unique_selection("5-7, 6-8", &held).unwrap_err(),
            "#6 is listed twice"
        );
        // An overlap reported for the second token's start.
        assert_eq!(
            parse_unique_selection("3-9, 4", &held).unwrap_err(),
            "#4 is listed twice"
        );
    }

    #[test]
    fn parse_unique_selection_empty_selection_is_a_typed_error() {
        let held = held_unique();
        assert_eq!(
            parse_unique_selection("", &held).unwrap_err(),
            "No unique IDs"
        );
        assert_eq!(
            parse_unique_selection(",,", &held).unwrap_err(),
            "No unique IDs"
        );
        // A trailing comma is fine (not an error, not empty).
        assert_eq!(parse_unique_selection("5,", &held).unwrap(), vec![(5, 5)]);
        // No held ids at all: even a held-looking range is "not held".
        assert_eq!(
            parse_unique_selection("0", &[]).unwrap_err(),
            "#0 is not held"
        );
    }

    #[test]
    fn expand_unique_ranges_expands_in_sorted_order() {
        let pairs = vec![(0, 1), (150, 150)];
        assert_eq!(expand_unique_ranges(&pairs), vec![0, 1, 150]);
    }

    /// A holder of a single 100k-id run typing `0-99999` (set_unique runs this
    /// on every keystroke): a 100k-id range costs what a 10-id range does —
    /// the old per-id `contains` loop took seconds here. P6-V42 (finding 070
    /// item 6): measured against a baseline in the same run (the same 100
    /// validations of `0-9`), not a fixed 10 ms that a loaded machine can
    /// overrun: 50× the baseline plus 50 ms of scheduling slack, where the
    /// old walk costs about 10,000× the baseline. Both times are printed.
    #[test]
    fn parse_unique_selection_large_range_costs_what_a_small_one_does() {
        let held = [0u64, 100_000];
        let time_100 = |selection: &str| {
            // Warm the measurement up (avoid a one-shot flake on a cold allocator).
            for _ in 0..10 {
                assert!(parse_unique_selection(selection, &held).is_ok());
            }
            let start = std::time::Instant::now();
            for _ in 0..100 {
                assert!(parse_unique_selection(selection, &held).is_ok());
            }
            start.elapsed()
        };
        let small = time_100("0-9");
        let elapsed = time_100("0-99999");
        eprintln!("100 validations: `0-9` {small:?}, `0-99999` {elapsed:?}");
        let bound = small * 50 + std::time::Duration::from_millis(50);
        assert!(
            elapsed < bound,
            "100 validations of `0-99999` over a 100k-id run took {elapsed:?} \
             (bound {bound:?}: 50× the `0-9` baseline {small:?} + 50 ms)"
        );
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
        // P6-X68: the Raw/no-metadata shapes say the list badge's word too.
        assert_eq!(
            status_of(None, Some(MetaSource::Raw)),
            ("Unverified".to_owned(), false)
        );
        assert_eq!(status_of(None, None), ("Unverified".to_owned(), false));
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
        assert_eq!(r.amount, "12.5 GAMMA", "the amount carries the ticker");
        assert_eq!(r.caption, "", "a non-unique verified row has no caption");
        assert_eq!(r.status, "Verified");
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
        assert_eq!(r.amount, "10 ROOT|sub");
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
        assert_eq!(r.amount, "101 PFP", "the count carries the ticker");
        assert_eq!(r.caption, "#0–#99, #150");
        assert_eq!(r.status, "Verified");
        assert!(!r.unverified);
    }

    #[test]
    fn row_unverified_title_caption_units_and_badge() {
        let b = bal(&aid("a1b2"), None, 12_000_000, vec![0, 100]);
        let r = row_view(&b, None);
        assert_eq!(r.name, "Unverified asset", "the row title");
        assert_eq!(r.amount, "12,000,000 units", "raw base units + 'units'");
        assert_eq!(
            r.caption, "a1b20000… · metadata unverified — sending disabled",
            "the short id + the disabled-sending sentence"
        );
        assert_eq!(r.status, "Unverified", "the badge word");
        assert!(r.unverified);

        // Metadata from an UNVERIFIED source is equally unusable (PLAN §6.8):
        // the same title/caption/unit/badge shape.
        let b = bal(
            &aid("a1b2"),
            Some(meta("N", 4, false)),
            12_000_000,
            Vec::new(),
        );
        let r = row_view(&b, Some(MetaSource::Unverified));
        assert!(r.unverified, "an unverified source disables the row");
        assert_eq!(r.name, "Unverified asset");
        assert_eq!(r.amount, "12,000,000 units");
        assert_eq!(r.status, "Unverified");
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
        assert_eq!(v.unit, "PFP · 101 NFTs");
        assert_eq!(v.decimals, "0");
        assert_eq!(v.ranges, "#0–#99, #150");
    }

    #[test]
    fn unit_line_is_singular_for_one_id() {
        // P5-V-F3 N4: "1 NFT", not "1 NFTs".
        let mut vm = AssetsVm::new();
        let id = aid("one");
        vm.set_assets(
            vec![bal(&id, Some(meta("ONE", 0, true)), ASSET_UNIT, vec![7, 8])],
            HashMap::from([(id.clone(), MetaSource::Verified)]),
        );
        vm.open_detail(&id);
        let v = vm.detail_view();
        assert_eq!(v.amount, "1");
        assert_eq!(v.unit, "ONE · 1 NFT");
    }

    #[test]
    fn nft_count_groups_and_pluralizes() {
        assert_eq!(nft_count(1), "1 NFT");
        assert_eq!(nft_count(2), "2 NFTs");
        assert_eq!(nft_count(101), "101 NFTs");
        assert_eq!(nft_count(1_010), "1,010 NFTs");
    }

    #[test]
    fn detail_view_unverified_disables_send() {
        let mut vm = AssetsVm::new();
        let id = aid("unk");
        vm.set_assets(vec![bal(&id, None, 12_000_000, Vec::new())], HashMap::new());
        vm.open_detail(&id);
        let v = vm.detail_view();
        assert!(v.has_asset);
        // P6-X68: the heading is the list's fixed title, not the cut raw id.
        assert_eq!(v.name, "Unverified asset");
        assert_eq!(v.status, "Unverified");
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
        // P6-UI2d (ui-design-pass part 2): an unverified row takes the fixed
        // title; the short id (which distinguishes the two rows here) rides
        // in the caption — the order assertion checks that.
        assert_eq!(v[0].name, "Unverified asset");
        assert_eq!(
            v[0].caption,
            "z0000000… · metadata unverified — sending disabled"
        );
        assert_eq!(v[1].name, "Unverified asset");
        assert_eq!(
            v[1].caption,
            "a0000000… · metadata unverified — sending disabled"
        );
    }

    /// The MetaSource round-trips its stored form (the cache table's string).
    #[test]
    fn meta_source_round_trip() {
        assert_eq!(
            MetaSource::from_str("verified").expect("parses"),
            MetaSource::Verified
        );
    }

    // ── the IPFS preview (P5-A4-2) ─────────────────────────────────────────

    /// A 2×2 PNG decodes to its RGBA8 rows (the `image` crate, S0).
    #[test]
    fn decode_preview_png_to_rgba8() {
        let mut img: image::RgbaImage = image::ImageBuffer::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
        img.put_pixel(0, 1, image::Rgba([0, 0, 255, 255]));
        img.put_pixel(1, 1, image::Rgba([255, 255, 255, 255]));
        let bytes = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut buf, image::ImageFormat::Png)
                .expect("encode png");
            buf.into_inner()
        };
        let decoded = decode_preview(&bytes).expect("png decodes");
        assert_eq!((decoded.0, decoded.1), (2, 2));
        assert_eq!(decoded.2.len(), 2 * 2 * 4);
        assert_eq!(&decoded.2[..4], &[255, 0, 0, 255], "first pixel red");
    }

    /// A two-frame GIF decodes its FIRST frame (frame 1 red, frame 2 green —
    /// every decoded pixel must be the red one). The bytes are a fixed
    /// 4×2 fixture (PIL-verified: frame 0 all red, frame 1 all green):
    /// `image 0.25.10`'s `animation` module is private, so the two-frame
    /// GIF can't be encoded inside the test.
    const GIF_TWO_FRAMES_RED_THEN_GREEN: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x04, 0x00, 0x02, 0x00, 0x81, 0x00, 0x00, 0xff, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0xff, 0x0b, 0x4e, 0x45,
        0x54, 0x53, 0x43, 0x41, 0x50, 0x45, 0x32, 0x2e, 0x30, 0x03, 0x01, 0x00, 0x00, 0x00, 0x21,
        0xf9, 0x04, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x02,
        0x00, 0x00, 0x08, 0x07, 0x00, 0x01, 0x08, 0x1c, 0x28, 0x30, 0x20, 0x00, 0x21, 0xf9, 0x04,
        0x01, 0x0a, 0x00, 0x01, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x02, 0x00, 0x81,
        0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x08, 0x07, 0x00, 0x01, 0x08, 0x1c, 0x28, 0x30, 0x20, 0x00, 0x3b,
    ];

    #[test]
    fn decode_preview_gif_shows_the_first_frame() {
        let decoded = decode_preview(GIF_TWO_FRAMES_RED_THEN_GREEN).expect("gif decodes");
        assert_eq!((decoded.0, decoded.1), (4, 2));
        for row in decoded.2.chunks_exact(4 * 4) {
            assert_eq!(
                row[..4],
                [255, 0, 0, 255],
                "first frame is red, not the green second"
            );
        }
    }

    /// Garbage bytes are a typed error (never a panic — rule 5).
    #[test]
    fn decode_preview_garbage_is_a_typed_error() {
        let err = decode_preview(b"definitely not an image").expect_err("garbage fails");
        assert_eq!(err, "This preview isn't an image the wallet can show");
    }

    /// A new asset fetches; an image is kept (no re-fetch on every tap); a
    /// different asset fetches again.
    #[test]
    fn preview_begin_fetches_only_when_due() {
        let a = aid("a");
        let b = aid("b");
        let mut vm = AssetsVm::new();
        vm.open_detail(&a);
        assert!(vm.begin_preview(&a), "first open of A fetches");
        assert_eq!(vm.preview_view().state, "loading");
        vm.apply_preview(
            a.clone(),
            PreviewOutcome::Image {
                width: 2,
                height: 2,
                bytes: vec![0u8; 16],
            },
        );
        assert_eq!(vm.preview_view().state, "image");
        assert!(!vm.begin_preview(&a), "a shown image is kept (no re-fetch)");
        vm.open_detail(&b);
        assert!(vm.begin_preview(&b), "opening B fetches");
        assert_eq!(vm.selected(), Some(b.as_str()));
    }

    /// "Not now" dismisses the consent sheet and it does NOT re-pop this
    /// session (the first-open pop-up); the setting stays `ask`.
    #[test]
    fn preview_not_now_does_not_repop() {
        let a = aid("a");
        let mut vm = AssetsVm::new();
        vm.open_detail(&a);
        vm.begin_preview(&a);
        vm.apply_preview(
            a.clone(),
            PreviewOutcome::NeedsConsent {
                gateway: "https://ipfs.io".into(),
            },
        );
        assert_eq!(vm.preview_view().state, "consent");
        assert_eq!(vm.preview_view().gateway, "https://ipfs.io");
        vm.dismiss_consent();
        assert_eq!(vm.preview_view().state, "", "the sheet is down");
        assert!(!vm.begin_preview(&a), "no re-fetch after Not now");
    }

    /// A result for a DIFFERENT asset than the selected one is dropped (a
    /// stale fetch); the selected asset's result applies.
    #[test]
    fn preview_stale_result_is_dropped() {
        let a = aid("a");
        let b = aid("b");
        let mut vm = AssetsVm::new();
        vm.open_detail(&a);
        vm.begin_preview(&a);
        vm.apply_preview(b, PreviewOutcome::NotACid);
        assert_eq!(
            vm.preview_view().state,
            "loading",
            "the stale B result is dropped (A still loading)"
        );
        vm.apply_preview(a, PreviewOutcome::NotACid);
        assert_eq!(vm.preview_view().state, "no-preview");
    }

    // ── P6-X144: the recent section's amount (this wallet's asset net) ────

    fn leg(amount: i64, asset_id: &str) -> ScriptView {
        ScriptView {
            script: Vec::new(),
            address: None,
            value_sats: None,
            is_ours: true,
            asset: Some(AssetTransfer {
                asset_id: asset_id.to_owned(),
                is_unique: false,
                unique_id: None,
                amount,
            }),
        }
    }

    fn foreign_leg(amount: i64, asset_id: &str) -> ScriptView {
        let mut l = leg(amount, asset_id);
        l.is_ours = false;
        l
    }

    fn detail(outputs: Vec<ScriptView>, inputs: Vec<ScriptView>) -> TxDetail {
        TxDetail {
            summary: TxSummary {
                txid: Txid::of(&[7u8; 8]),
                height: Some(200),
                timestamp: 1_700_000_000,
                status: TxStatus::Final,
                net_sats: 0,
                label: None,
                instant_locked: false,
                consolidation: false,
                issue: None,
                reward: None,
                kind: Default::default(),
            },
            inputs,
            outputs,
            miner_fee_sats: None,
            special_fee_sats: None,
        }
    }

    #[test]
    fn recent_amount_is_the_wallets_gain() {
        // Own outputs minus own inputs of the same asset (the foreign legs
        // never count).
        let gold = aid("g");
        let tx = detail(
            vec![leg(500_000, &gold), foreign_leg(999_000, &gold)],
            vec![leg(200_000, &gold)],
        );
        assert_eq!(asset_net(&tx, &gold), Some(300_000));
    }

    #[test]
    fn recent_amount_is_the_wallets_loss() {
        let gold = aid("g");
        let tx = detail(vec![leg(100_000, &gold)], vec![leg(700_000, &gold)]);
        assert_eq!(asset_net(&tx, &gold), Some(-600_000));
    }

    #[test]
    fn recent_amount_counts_own_change_only() {
        // A foreign output that carries the asset moves no coin of THIS
        // wallet: the net stays zero.
        let gold = aid("g");
        let tx = detail(
            vec![foreign_leg(1_000_000, &gold)],
            vec![foreign_leg(1_000_000, &gold)],
        );
        assert_eq!(asset_net(&tx, &gold), Some(0));
    }

    #[test]
    fn recent_amount_is_empty_on_an_i64_overflow() {
        // Chain data: a wrong `amount` overflows the checked arithmetic —
        // the row shows no amount (no panic).
        let gold = aid("g");
        let tx = detail(vec![leg(i64::MAX, &gold), leg(i64::MAX, &gold)], Vec::new());
        assert_eq!(asset_net(&tx, &gold), None);
    }

    #[test]
    fn recent_rows_first_asset_keeps_the_first() {
        // Several assets in one transaction: the first one, in legs order
        // (outputs before inputs), as the Activity rows do today.
        let gold = aid("g");
        let silver = aid("s");
        let tx = detail(
            vec![leg(100, &silver), leg(200, &gold)],
            vec![leg(300, &aid("b"))],
        );
        assert_eq!(first_asset(&tx).as_deref(), Some(silver.as_str()));
    }

    #[test]
    fn recent_rows_trailing_follows_the_held_decimals() {
        let gold = aid("g");
        let mut vm = AssetsVm::new();
        // The wallet holds GOLD with verified metadata (two decimals) — the
        // amount is signed and decimal; the other asset is not held — no
        // metadata, so the amount stays empty.
        vm.set_assets(
            vec![bal(&gold, Some(meta("GOLD", 2, false)), 5_000_000, vec![])],
            std::collections::HashMap::new(),
        );
        // Asset amounts sit on the 10^8 grid (ERRATA, P5-A4-1b): 123_000_000
        // is 1.23 at the two decimals.
        let gold_tx = detail(vec![leg(123_000_000, &gold)], Vec::new());
        let other_tx = detail(vec![leg(999, &aid("x"))], Vec::new());
        vm.set_recent(vec![gold_tx, other_tx], Some(200));
        let rows = vm.recent_rows(1_700_000_000);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].trailing, "+1.23");
        assert_eq!(rows[1].trailing, "");
    }

    #[test]
    fn recent_rows_are_capped_and_cleared_on_lock() {
        let mut vm = AssetsVm::new();
        let tx = || detail(Vec::new(), Vec::new());
        let mut rows = Vec::new();
        for _ in 0..7 {
            rows.push(tx());
        }
        vm.set_recent(rows, Some(100));
        assert_eq!(vm.recent_rows(0).len(), RECENT_LIMIT);
        vm.on_lock();
        assert!(vm.recent.is_empty());
        assert!(vm.recent_rows(0).is_empty());
    }

    /// Every state maps to its screen word (the Fable 042 rendering).
    #[test]
    fn preview_state_words() {
        let a = aid("a");
        let mut vm = AssetsVm::new();
        vm.open_detail(&a);
        vm.begin_preview(&a);
        assert_eq!(vm.preview_view().state, "loading");
        vm.apply_preview(a.clone(), PreviewOutcome::Disabled);
        assert_eq!(vm.preview_view().state, "off");
        vm.apply_preview(
            a.clone(),
            PreviewOutcome::NeedsConsent {
                gateway: "g".into(),
            },
        );
        assert_eq!(vm.preview_view().state, "consent");
        vm.dismiss_consent();
        assert_eq!(vm.preview_view().state, "");
        vm.apply_preview(a.clone(), PreviewOutcome::NotACid);
        assert_eq!(vm.preview_view().state, "no-preview");
        vm.apply_preview(
            a.clone(),
            PreviewOutcome::Failed {
                message: "m".into(),
            },
        );
        assert_eq!(vm.preview_view().state, "failed");
        assert_eq!(vm.preview_view().error, "m");
    }
}
