//! The create-asset form (P6-AS9a; ASSET-CREATE-SPEC §4 and §3.2 steps 1-2,
//! card A9 first half): the fields with their live 1.4 checks, the live
//! maximum-supply line (Q1), the owner picker (`Your first address` first,
//! `New address` for a wallet that holds an HD receive address — Q5) and
//! the Mint-to picker (`Same as owner` default, wallet addresses, the
//! outside-address row with its confirm popup — Q3). Review builds the
//! [`AssetCreateRequest`] and calls `Core::draft_asset_create` through the
//! door; on `Err` the refusal shows inline and the form stays.
//!
//! TODO(P6-AS9b): the review sheet, the confirm and the name-check states
//! open from `last_draft` — the draft result is stored there, not consumed.
//!
//! Local checks only (spec §1.4; the explorer name check of A11 is a
//! separate card and is NOT part of this form): the reserved names and the
//! root pattern live in Core's `assets.cpp IsAssetNameValid` — mirrored
//! here as a display-side check because rl-gui depends on rl-core only
//! (PLAN §4.3); the draft still gets Core's own refusal for anything missed.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, CoreError, OwnerChoice, TargetChoice,
};
use rl_core::Chain;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::messages as m;
use super::router::Screen;
use super::tx_detail::params_for;
use super::{AppVm, VmResult, flatten_result, with_vm};
use crate::core_handle::CoreHandle;
use crate::{App, AssetCreate as AssetCreateGlobal};

/// Core's RPC limit for the amount per mint, whole units (spec 1.4,
/// rpcassets.cpp:248).
pub const MAX_AMOUNT_PER_MINT: u64 = 21_000_000_000;
/// Core's RPC limit for the number of mints (spec 1.4, rpcassets.cpp:259).
pub const MAX_MINTS: u32 = 65535;
/// The IPFS reference hash limit (spec 1.4, providertx.cpp:187-216).
pub const MAX_REF_HASH_LEN: usize = 128;
/// Root name bounds (Core assets.cpp `IsAssetNameValid`, spec 1.4).
const NAME_MIN_LEN: usize = 3;
const NAME_MAX_LEN: usize = 128;
/// Root names Core reserves (assets.cpp `rtm_names`; the ones that can pass
/// the upper-case pattern — the rest already fail it).
const RESERVED_NAMES: [&str; 4] = ["RTM", "RAPTOREUM", "WRTM", "RTMCOIN"];
/// The Consolidate picker's first row (tools.rs `FIRST_ADDRESS`).
const FIRST_ADDRESS: &str = "Your first address";
/// The Mint-to picker's last row (spec 4).
const OUTSIDE_ROW: &str = "Another wallet's address…";

/// Core's root-name rule (spec 1.4): 3 to 128 bytes, every byte in
/// `[A-Z0-9._]`. Mirrored locally for the live field check (see the module
/// doc for why).
fn is_valid_root_name(name: &str) -> bool {
    if !(NAME_MIN_LEN..=NAME_MAX_LEN).contains(&name.len()) {
        return false;
    }
    name.bytes().all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_'))
}

/// The name field's live error (spec 4): a reserved name has its own
/// sentence; everything else that fails the pattern gets the general one.
/// An empty name is not yet entered — no error, and Review stays off.
#[must_use]
pub fn name_error(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return None;
    }
    if RESERVED_NAMES.contains(&name) {
        return Some(m::ASSET_NAME_RESERVED_ERROR);
    }
    if !is_valid_root_name(name) {
        return Some(m::ASSET_NAME_ERROR);
    }
    None
}

/// A digit string as u64 (20+ digits overflow: `parse` refuses them).
fn parse_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The amount-per-mint field (spec 4): a whole number, 1 to 21,000,000,000.
#[must_use]
pub fn amount_error(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return None;
    }
    match parse_u64(text).filter(|v| (1..=MAX_AMOUNT_PER_MINT).contains(v)) {
        Some(_) => None,
        None => Some(m::ASSET_AMOUNT_ERROR),
    }
}

/// The number-of-mints field (spec 4): 1 to 65535.
#[must_use]
pub fn mints_error(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return None;
    }
    match parse_u64(text).filter(|v| (1..=MAX_MINTS as u64).contains(v)) {
        Some(_) => None,
        None => Some(m::ASSET_MINTS_ERROR),
    }
}

/// The decimals field (spec 4): 0 to 8.
#[must_use]
pub fn decimals_error(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return None;
    }
    match parse_u64(text).filter(|v| *v <= 8) {
        Some(_) => None,
        None => Some(m::ASSET_DECIMALS_ERROR),
    }
}

/// The IPFS-hash field (spec 4): at most 128 characters; empty is fine.
#[must_use]
pub fn ref_hash_error(text: &str) -> Option<&'static str> {
    if text.chars().count() > MAX_REF_HASH_LEN {
        Some(m::ASSET_REF_HASH_ERROR)
    } else {
        None
    }
}

/// Spec 4 (Q1): the live line under the amount and mints fields —
/// `Maximum supply: {amount} × {mints} mints = {total} {NAME}` — while both
/// numbers are entered and in range; the name joins once it is non-empty.
#[must_use]
pub fn max_supply_line(name: &str, amount: &str, mints: &str) -> String {
    let Some(amount) = parse_u64(amount).filter(|v| *v >= 1) else {
        return String::new();
    };
    let Some(mints) = parse_u64(mints).filter(|v| (1..=MAX_MINTS as u64).contains(v)) else {
        return String::new();
    };
    let Some(total) = amount.checked_mul(mints) else {
        return String::new();
    };
    if name.is_empty() {
        format!("Maximum supply: {amount} × {mints} mints = {total}")
    } else {
        format!("Maximum supply: {amount} × {mints} mints = {total} {name}")
    }
}

/// An address shortened to its first and last six characters (the
/// Consolidate picker's rows, tools.rs `short_address`; a short string
/// stays whole).
fn short_address(s: &str) -> String {
    let n = s.chars().count();
    if n <= 16 {
        return s.to_owned();
    }
    let head: String = s.chars().take(6).collect();
    let tail: String = s.chars().skip(n - 6).collect();
    format!("{head}…{tail}")
}

/// A picker row, Consolidate's shape (tools.rs `row_text`):
/// "label · REJf93…3anB3e", or the short address alone.
fn choice_row(c: &AssetOwnerChoice, params: &rl_core::Params) -> String {
    let addr = c.address.display(params);
    let short = short_address(&addr);
    match c.label.as_deref() {
        Some(l) if !l.is_empty() => format!("{l} · {short}"),
        _ => short,
    }
}

/// The owner picker selection (spec Q3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerSel {
    /// A row of the choices list.
    Row(u32),
    /// The `New address` button: the next unused receive address (HD
    /// wallets only).
    New,
}

/// The Mint-to picker selection (spec Q3): the owner (default), one of the
/// wallet's addresses, or an outside address behind the confirm popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetSel {
    /// The owner address.
    SameAsOwner,
    /// A row of the choices list.
    Row(u32),
    /// The typed address outside this wallet (the popup must be confirmed).
    Other,
}

/// The form's async boundary (the tools.rs `ToolsDoor` pattern): the fake
/// in tests and Core share this shape.
pub trait AssetCreateDoor: Send + Sync {
    /// `Core::asset_owner_choices`: the owner picker's rows.
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    );
    /// `Core::draft_asset_create`: the review's draft.
    fn draft(
        &self,
        req: AssetCreateRequest,
        done: Box<dyn FnOnce(Result<AssetCreateDraft, CoreError>) + Send + 'static>,
    );
}

/// The production door: every call runs on the Core command thread.
pub struct CoreAssetCreateDoor {
    handle: CoreHandle,
}

impl CoreAssetCreateDoor {
    /// A door over the app's Core handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self { handle }
    }
}

impl AssetCreateDoor for CoreAssetCreateDoor {
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.asset_owner_choices()),
            move |res| done(flatten_result(res)),
        );
    }

    fn draft(
        &self,
        req: AssetCreateRequest,
        done: Box<dyn FnOnce(Result<AssetCreateDraft, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.draft_asset_create(req)),
            move |res| done(flatten_result(res)),
        );
    }
}

/// The async results that come back through `VmResult::AssetCreate`.
#[derive(Debug)]
pub enum AssetCreateResult {
    /// The owner picker's rows landed.
    OwnerChoices(Result<Vec<AssetOwnerChoice>, CoreError>),
    /// The review's draft landed (or was refused).
    Draft(Result<AssetCreateDraft, CoreError>),
}

/// What the screen shows; equal views are not written twice.
#[derive(Clone, Debug, PartialEq)]
struct View {
    name_error: String,
    decimals_error: String,
    amount_error: String,
    mints_error: String,
    ref_hash_error: String,
    max_supply: String,
    updatable: bool,
    owner_title: String,
    owner_short: String,
    owner_rows: Vec<String>,
    owner_sel: i32,
    owner_open: bool,
    new_address_available: bool,
    imported_warning: String,
    target_title: String,
    target_short: String,
    target_rows: Vec<String>,
    target_sel: i32,
    target_open: bool,
    outside_shown: bool,
    outside_error: String,
    outside_done: bool,
    popup_open: bool,
    review_enabled: bool,
    in_flight: bool,
    refusal: String,
    fee_line: String,
}

/// The create-asset form's view-model (the screen binds only; every string
/// is built here, PLAN §7 rule 1).
pub struct AssetCreateVm {
    door: Option<Arc<dyn AssetCreateDoor>>,
    network: Chain,
    // The fields (raw text; the errors are derived on read).
    name: String,
    decimals: String,
    amount: String,
    mints: String,
    reference_hash: String,
    updatable: bool,
    // The owner picker (spec Q3): the rows arrive through the door.
    choices: Vec<AssetOwnerChoice>,
    owner_sel: Option<OwnerSel>,
    owner_open: bool,
    // The Mint-to picker (spec Q3): the owner is the default.
    target_sel: TargetSel,
    target_open: bool,
    outside_address: String,
    outside_confirmed: bool,
    popup_open: bool,
    // The review (P6-AS9b opens the sheet from `last_draft`).
    in_flight: bool,
    refusal: String,
    fee_rtm: Option<u32>,
    /// TODO(P6-AS9b): the review sheet (confirm, reject texts, the
    /// name-check states) opens from this draft result.
    last_draft: Option<AssetCreateDraft>,
    last_view: Option<View>,
}

impl AssetCreateVm {
    /// The card as it opens: empty fields, `Allow changes later` off,
    /// Mint-to on `Same as owner` (spec Q3).
    #[must_use]
    pub fn new() -> Self {
        Self {
            door: None,
            network: Chain::Mainnet,
            name: String::new(),
            decimals: String::new(),
            amount: String::new(),
            mints: String::new(),
            reference_hash: String::new(),
            updatable: false,
            choices: Vec::new(),
            owner_sel: None,
            owner_open: false,
            target_sel: TargetSel::SameAsOwner,
            target_open: false,
            outside_address: String::new(),
            outside_confirmed: false,
            popup_open: false,
            in_flight: false,
            refusal: String::new(),
            fee_rtm: None,
            last_draft: None,
            last_view: None,
        }
    }

    /// The network the outside-address check parses against.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
    }

    /// The test door (production wiring uses the Core door from AppVm).
    pub fn set_door(&mut self, door: Arc<dyn AssetCreateDoor>) {
        self.door = Some(door);
    }

    // ── The fields ──

    pub fn name_edited(&mut self, text: &str) {
        self.name = text.to_owned();
    }
    pub fn decimals_edited(&mut self, text: &str) {
        self.decimals = text.to_owned();
    }
    pub fn amount_edited(&mut self, text: &str) {
        self.amount = text.to_owned();
    }
    pub fn mints_edited(&mut self, text: &str) {
        self.mints = text.to_owned();
    }
    pub fn reference_hash_edited(&mut self, text: &str) {
        self.reference_hash = text.to_owned();
    }
    pub fn updatable_set(&mut self, on: bool) {
        self.updatable = on;
    }

    // ── The owner picker (spec Q3) ──

    /// The door (the AppVm fires `owner_choices` / `draft` through it, as
    /// it does for Tools — the results come back over `VmResult::AssetCreate`).
    #[must_use]
    pub fn door(&self) -> Option<&Arc<dyn AssetCreateDoor>> {
        self.door.as_ref()
    }

    /// The box toggled.
    pub fn owner_toggled(&mut self) {
        self.owner_open = !self.owner_open;
    }

    /// A row was picked.
    pub fn owner_picked(&mut self, row: i32) {
        if let Some(i) = row.try_into().ok().filter(|i| (*i as usize) < self.choices.len()) {
            self.owner_sel = Some(OwnerSel::Row(i));
        }
        self.owner_open = false;
    }

    /// A wallet with only imported keys has no `New address` button
    /// (spec Q5): the choice list carries the flag.
    #[must_use]
    pub fn new_address_available(&self) -> bool {
        self.choices.iter().any(|c| !c.imported)
    }

    /// The `New address` button (the next unused receive address).
    pub fn new_address_pressed(&mut self) {
        if self.new_address_available() {
            self.owner_sel = Some(OwnerSel::New);
        }
        self.owner_open = false;
    }

    // ── The Mint-to picker (spec Q3) ──

    /// The box toggled.
    pub fn target_toggled(&mut self) {
        self.target_open = !self.target_open;
    }

    /// A row was picked: 0 = `Same as owner`, 1..=n a wallet address,
    /// n+1 = the outside-address row.
    pub fn target_picked(&mut self, row: i32) {
        let n = self.choices.len() as i32;
        self.target_sel = if row == 0 {
            TargetSel::SameAsOwner
        } else if (1..=n).contains(&row) {
            TargetSel::Row((row - 1) as u32)
        } else if row == n + 1 {
            TargetSel::Other
        } else {
            self.target_sel
        };
        self.target_open = false;
    }

    /// The outside address was edited: a change voids the confirmation.
    pub fn outside_address_edited(&mut self, text: &str) {
        if text != self.outside_address {
            self.outside_address = text.to_owned();
            self.outside_confirmed = false;
        }
    }

    /// The outside address's live error (spec 4): parsed against the
    /// network's parameters; empty is not yet entered.
    #[must_use]
    pub fn outside_address_error(&self) -> Option<&'static str> {
        if self.outside_address.is_empty() {
            return None;
        }
        m::address_error(&self.outside_address, params_for(self.network))
    }

    // ── The popup and the review (spec 4) ──

    /// `Cancel` on the outside-address popup.
    pub fn outside_popup_cancel(&mut self) {
        self.popup_open = false;
    }

    /// `Use this address` on the popup: the press continues straight into
    /// the review (the AppVm re-calls `review_requested`).
    pub fn outside_popup_confirm(&mut self) {
        self.popup_open = false;
        self.outside_confirmed = true;
    }

    /// The outside-address popup is up (Escape cancels it, like Cancel).
    #[must_use]
    pub fn popup_is_open(&self) -> bool {
        self.popup_open
    }

    /// `Review`: returns the request to fire when the form is valid and —
    /// for an outside target — confirmed; opens the warning popup instead
    /// when the outside address still needs confirming.
    #[must_use]
    pub fn review_requested(&mut self) -> Option<AssetCreateRequest> {
        if !self.review_enabled() {
            return None;
        }
        if matches!(self.target_sel, TargetSel::Other) && !self.outside_confirmed {
            self.popup_open = true;
            return None;
        }
        self.in_flight = true;
        Some(self.build_request())
    }

    /// Review stays off while any field is bad (card item 2): all of them
    /// entered and valid, an owner picked, and an outside target valid.
    #[must_use]
    pub fn review_enabled(&self) -> bool {
        !self.in_flight
            && !self.name.is_empty()
            && self.name_error().is_none()
            && self.decimals_error().is_none()
            && self.amount_error().is_none()
            && self.mints_error().is_none()
            && self.ref_hash_error().is_none()
            && self.owner_sel.is_some()
            && match self.target_sel {
                TargetSel::Other => {
                    !self.outside_address.trim().is_empty() && self.outside_address_error().is_none()
                }
                _ => true,
            }
    }

    /// The live field errors (None = not yet entered, not an error).
    #[must_use]
    pub fn name_error(&self) -> Option<&'static str> {
        name_error(&self.name)
    }
    #[must_use]
    pub fn amount_error(&self) -> Option<&'static str> {
        amount_error(&self.amount)
    }
    #[must_use]
    pub fn mints_error(&self) -> Option<&'static str> {
        mints_error(&self.mints)
    }
    #[must_use]
    pub fn decimals_error(&self) -> Option<&'static str> {
        decimals_error(&self.decimals)
    }
    #[must_use]
    pub fn ref_hash_error(&self) -> Option<&'static str> {
        ref_hash_error(&self.reference_hash)
    }

    /// The live maximum-supply line (spec 4 / Q1).
    #[must_use]
    pub fn max_supply_line(&self) -> String {
        max_supply_line(&self.name, &self.amount, &self.mints)
    }

    /// The [AssetCreateRequest] the review fires (card item 4).
    #[must_use]
    pub fn build_request(&self) -> AssetCreateRequest {
        let params = params_for(self.network);
        let owner = match self.owner_sel {
            Some(OwnerSel::New) => OwnerChoice::New,
            Some(OwnerSel::Row(i)) => self
                .choices
                .get(i as usize)
                .map_or(OwnerChoice::New, |c| {
                    OwnerChoice::Address(c.address.display(params))
                }),
            None => OwnerChoice::New,
        };
        let target = match self.target_sel {
            TargetSel::SameAsOwner => TargetChoice::SameAsOwner,
            TargetSel::Row(i) => self.choices.get(i as usize).map_or_else(
                || TargetChoice::SameAsOwner,
                |c| TargetChoice::Address(c.address.display(params)),
            ),
            TargetSel::Other => TargetChoice::Address(self.outside_address.clone()),
        };
        AssetCreateRequest {
            name: self.name.clone(),
            decimals: parse_u64(&self.decimals).unwrap_or_default() as u8,
            amount_per_mint: parse_u64(&self.amount).unwrap_or_default(),
            max_mints: parse_u64(&self.mints).unwrap_or_default() as u32,
            updatable: self.updatable,
            reference_hash: self.reference_hash.clone(),
            owner,
            target,
        }
    }

    /// The async results landed (the VmResult pump calls this).
    pub fn apply_result(&mut self, r: AssetCreateResult) {
        match r {
            AssetCreateResult::OwnerChoices(Ok(choices)) => {
                self.choices = choices;
                // The default is the first row ("Your first address").
                if self.owner_sel.is_none() && !self.choices.is_empty() {
                    self.owner_sel = Some(OwnerSel::Row(0));
                }
            }
            AssetCreateResult::OwnerChoices(Err(_)) => {
                // The picker stays empty (a watch-only wallet's rows never
                // arrive): Review stays off, the form is unusable — Core's
                // S-R6 covers it at the draft.
            }
            AssetCreateResult::Draft(Ok(d)) => {
                self.in_flight = false;
                self.fee_rtm = Some(d.fee_rtm);
                // TODO(P6-AS9b): the review sheet opens from the draft
                // (confirm / reject texts, the name-check states); the
                // result is stored, not consumed.
                self.last_draft = Some(d);
            }
            AssetCreateResult::Draft(Err(e)) => {
                self.in_flight = false;
                // The refusal shows inline and the form stays (card item 4).
                self.refusal = m::asset_draft_refusal(&e);
            }
        }
    }

    // ── The view ──

    fn imported_warning(&self) -> String {
        match self.owner_sel {
            Some(OwnerSel::Row(i))
                if self.choices.get(i as usize).is_some_and(|c| c.imported) =>
            {
                m::ASSET_IMPORTED_OWNER_WARNING.to_owned()
            }
            _ => String::new(),
        }
    }

    /// The owner box's two lines (title, short address).
    fn owner_box(&self) -> (String, String) {
        let params = params_for(self.network);
        match self.owner_sel {
            Some(OwnerSel::New) => (m::NEW_ADDRESS_LABEL.to_owned(), String::new()),
            Some(OwnerSel::Row(i)) => self.choices.get(i as usize).map_or_else(
                || (String::new(), String::new()),
                |c| {
                    let addr = c.address.display(params);
                    let title = c
                        .label
                        .clone()
                        .unwrap_or_else(|| short_address(&addr));
                    (title, short_address(&addr))
                },
            ),
            None => (String::new(), String::new()),
        }
    }

    /// The Mint-to box's two lines.
    fn target_box(&self) -> (String, String) {
        let params = params_for(self.network);
        match self.target_sel {
            TargetSel::SameAsOwner => {
                let short = self.owner_box().1;
                (m::SAME_AS_OWNER.to_owned(), short)
            }
            TargetSel::Row(i) => self.choices.get(i as usize).map_or_else(
                || (String::new(), String::new()),
                |c| {
                    let addr = c.address.display(params);
                    let title = c
                        .label
                        .clone()
                        .unwrap_or_else(|| short_address(&addr));
                    (title, short_address(&addr))
                },
            ),
            TargetSel::Other => (
                m::OUTSIDE_ROW_LABEL.to_owned(),
                short_address(&self.outside_address),
            ),
        }
    }

    /// The Mint-to list's rows: `Same as owner`, the wallet addresses,
    /// then the outside-address row (spec Q3).
    fn target_rows(&self) -> Vec<String> {
        let params = params_for(self.network);
        let mut rows = vec![m::SAME_AS_OWNER.to_owned()];
        rows.extend(self.choices.iter().map(|c| choice_row(c, params)));
        rows.push(m::OUTSIDE_ROW_LABEL.to_owned());
        rows
    }

    fn view(&self) -> View {
        let (owner_title, owner_short) = self.owner_box();
        let (target_title, target_short) = self.target_box();
        let params = params_for(self.network);
        View {
            name_error: self.name_error().unwrap_or_default().to_owned(),
            decimals_error: self.decimals_error().unwrap_or_default().to_owned(),
            amount_error: self.amount_error().unwrap_or_default().to_owned(),
            mints_error: self.mints_error().unwrap_or_default().to_owned(),
            ref_hash_error: self.ref_hash_error().unwrap_or_default().to_owned(),
            max_supply: self.max_supply_line(),
            updatable: self.updatable,
            owner_title,
            owner_short,
            owner_rows: self.choices.iter().map(|c| choice_row(c, params)).collect(),
            owner_sel: match self.owner_sel {
                Some(OwnerSel::Row(i)) => i as i32,
                Some(OwnerSel::New) => -1,
                None => -2,
            },
            owner_open: self.owner_open,
            new_address_available: self.new_address_available(),
            imported_warning: self.imported_warning(),
            target_title,
            target_short,
            target_rows: self.target_rows(),
            target_sel: match self.target_sel {
                TargetSel::SameAsOwner => 0,
                TargetSel::Row(i) => i as i32 + 1,
                TargetSel::Other => self.choices.len() as i32 + 1,
            },
            target_open: self.target_open,
            outside_shown: matches!(self.target_sel, TargetSel::Other),
            outside_error: self.outside_address_error().unwrap_or_default().to_owned(),
            outside_done: matches!(self.target_sel, TargetSel::Other) && self.outside_confirmed,
            popup_open: self.popup_open,
            review_enabled: self.review_enabled(),
            in_flight: self.in_flight,
            refusal: self.refusal.clone(),
            fee_line: self.fee_rtm.map(m::asset_fee_line).unwrap_or_default(),
        }
    }
}

impl Default for AssetCreateVm {
    fn default() -> Self {
        Self::new()
    }
}

/// Write the view into the screen's global (the tools.rs `sync_tools`
/// pattern): equal views are not written twice.
pub fn sync_to_global(app: &Rc<App>, vm: &mut AssetCreateVm) {
    let g = app.global::<AssetCreateGlobal>();
    let v = vm.view();
    if vm.last_view.as_ref() == Some(&v) {
        return;
    }
    vm.last_view = Some(v.clone());
    g.set_name_error(SharedString::from(v.name_error));
    g.set_decimals_error(SharedString::from(v.decimals_error));
    g.set_amount_error(SharedString::from(v.amount_error));
    g.set_mints_error(SharedString::from(v.mints_error));
    g.set_ref_hash_error(SharedString::from(v.ref_hash_error));
    g.set_max_supply(SharedString::from(v.max_supply));
    g.set_updatable(v.updatable);
    g.set_owner_title(SharedString::from(v.owner_title));
    g.set_owner_short(SharedString::from(v.owner_short));
    let owner_rows: Vec<SharedString> = v.owner_rows.iter().map(|r| r.into()).collect();
    g.set_owner_rows(ModelRc::new(VecModel::from(owner_rows)));
    g.set_owner_sel(v.owner_sel);
    g.set_owner_open(v.owner_open);
    g.set_new_address_available(v.new_address_available);
    g.set_imported_warning(SharedString::from(v.imported_warning));
    g.set_target_title(SharedString::from(v.target_title));
    g.set_target_short(SharedString::from(v.target_short));
    let target_rows: Vec<SharedString> = v.target_rows.iter().map(|r| r.into()).collect();
    g.set_target_rows(ModelRc::new(VecModel::from(target_rows)));
    g.set_target_sel(v.target_sel);
    g.set_target_open(v.target_open);
    g.set_outside_shown(v.outside_shown);
    g.set_outside_error(SharedString::from(v.outside_error));
    g.set_outside_done(v.outside_done);
    g.set_popup_open(v.popup_open);
    g.set_review_enabled(v.review_enabled);
    g.set_in_flight(v.in_flight);
    g.set_refusal(SharedString::from(v.refusal));
    g.set_fee_line(SharedString::from(v.fee_line));
}

/// Wire the global's callbacks to the VM (the wire_tools pattern).
pub fn wire_asset_create(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<AssetCreateGlobal>();
    let v = vm.clone();
    g.on_name_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_name_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_decimals_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_decimals_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_amount_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_amount_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_mints_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_mints_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_reference_hash_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_reference_hash_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_updatable_changed(move |on| with_vm(&v, |vm| vm.asset_create_updatable_set(on)));
    let v = vm.clone();
    g.on_owner_toggled(move || with_vm(&v, AppVm::asset_create_owner_toggled));
    let v = vm.clone();
    g.on_owner_picked(move |row| with_vm(&v, |vm| vm.asset_create_owner_picked(row)));
    let v = vm.clone();
    g.on_new_address_pressed(move || with_vm(&v, AppVm::asset_create_new_address_pressed));
    let v = vm.clone();
    g.on_target_toggled(move || with_vm(&v, AppVm::asset_create_target_toggled));
    let v = vm.clone();
    g.on_target_picked(move |row| with_vm(&v, |vm| vm.asset_create_target_picked(row)));
    let v = vm.clone();
    g.on_outside_address_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.asset_create_outside_address_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_popup_cancel(move || with_vm(&v, AppVm::asset_create_popup_cancel));
    let v = vm.clone();
    g.on_popup_confirm(move || with_vm(&v, AppVm::asset_create_popup_confirm));
    let v = vm.clone();
    g.on_review_requested(move || with_vm(&v, AppVm::asset_create_review_requested));
}

/// The card's AppVm surface (the tools.rs `impl AppVm` block): the door
/// results come back over `VmResult::AssetCreate`, the screen callbacks
/// land here, and the view is pushed into the `AssetCreate` global.
impl AppVm {
    /// Hand the card its Core door (tests pass a fake through the VM).
    pub fn set_asset_create_door(&mut self, door: Arc<dyn AssetCreateDoor>) {
        self.asset_create.set_door(door);
    }

    /// The card's state (a read-only test hook).
    #[must_use]
    pub fn asset_create(&self) -> &AssetCreateVm {
        &self.asset_create
    }

    /// Push the card's state into the `AssetCreate` global (equal views
    /// are not written twice).
    pub(super) fn sync_asset_create(&mut self) {
        sync_to_global(&self.app, &mut self.asset_create);
    }

    /// Entering the form: load the owner rows (the picker defaults to the
    /// first row when they land) and write the view once.
    pub(super) fn enter_asset_create(&mut self) {
        self.issue_asset_owner_choices();
        self.sync_asset_create();
    }

    fn issue_asset_owner_choices(&mut self) {
        let Some(door) = self.asset_create.door().cloned() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.owner_choices(Box::new(move |res| {
            let _ = tx.send(VmResult::AssetCreate(
                AssetCreateResult::OwnerChoices(res),
            ));
        }));
    }

    fn issue_asset_draft(&mut self, req: AssetCreateRequest) {
        let Some(door) = self.asset_create.door().cloned() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.draft(req, Box::new(move |res| {
            let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::Draft(res)));
        }));
    }

    /// A card door result (from [`AppVm::pump_results`]).
    pub(super) fn apply_asset_create_result(&mut self, r: AssetCreateResult) {
        self.asset_create.apply_result(r);
        self.sync_asset_create();
    }

    /// Escape while the outside-address popup is up: it cancels the popup
    /// (one layer at a time — the second press goes back).
    pub(super) fn asset_create_escape(&mut self) -> bool {
        if !self.asset_create.popup_is_open() {
            return false;
        }
        self.asset_create.outside_popup_cancel();
        self.sync_asset_create();
        true
    }

    // ── The screen's callbacks (the wire below lands them here) ──

    pub fn asset_create_name_edited(&mut self, text: &str) {
        self.asset_create.name_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_decimals_edited(&mut self, text: &str) {
        self.asset_create.decimals_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_amount_edited(&mut self, text: &str) {
        self.asset_create.amount_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_mints_edited(&mut self, text: &str) {
        self.asset_create.mints_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_reference_hash_edited(&mut self, text: &str) {
        self.asset_create.reference_hash_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_updatable_set(&mut self, on: bool) {
        self.asset_create.updatable_set(on);
        self.sync_asset_create();
    }

    pub fn asset_create_owner_toggled(&mut self) {
        self.asset_create.owner_toggled();
        self.sync_asset_create();
    }

    pub fn asset_create_owner_picked(&mut self, row: i32) {
        self.asset_create.owner_picked(row);
        self.sync_asset_create();
    }

    pub fn asset_create_new_address_pressed(&mut self) {
        self.asset_create.new_address_pressed();
        self.sync_asset_create();
    }

    pub fn asset_create_target_toggled(&mut self) {
        self.asset_create.target_toggled();
        self.sync_asset_create();
    }

    pub fn asset_create_target_picked(&mut self, row: i32) {
        self.asset_create.target_picked(row);
        self.sync_asset_create();
    }

    pub fn asset_create_outside_address_edited(&mut self, text: &str) {
        self.asset_create.outside_address_edited(text);
        self.sync_asset_create();
    }

    pub fn asset_create_popup_cancel(&mut self) {
        self.asset_create.outside_popup_cancel();
        self.sync_asset_create();
    }

    pub fn asset_create_popup_confirm(&mut self) {
        self.asset_create.outside_popup_confirm();
        self.sync_asset_create();
        // The press continues straight into the review (spec Q3).
        self.asset_create_review_requested();
    }

    pub fn asset_create_review_requested(&mut self) {
        let Some(req) = self.asset_create.review_requested() else {
            // Invalid, or the outside popup just opened: sync either way.
            self.sync_asset_create();
            return;
        };
        self.sync_asset_create();
        self.issue_asset_draft(req);
    }

    /// The Assets screen's `Create asset` button (card item 1): forward
    /// to the form — Back returns to the list.
    pub fn create_asset_requested(&mut self) {
        self.navigate(Screen::AssetCreate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_check_table() {
        // Valid: 3-128 of A-Z 0-9 . _.
        assert_eq!(name_error("ABC"), None);
        assert_eq!(name_error("RLTEST.5"), None);
        assert_eq!(name_error("A_B9"), None);
        // Too short / too long.
        assert_eq!(name_error("AB"), Some(m::ASSET_NAME_ERROR));
        assert_eq!(name_error(&"A".repeat(129)), Some(m::ASSET_NAME_ERROR));
        assert_eq!(name_error(&"A".repeat(128)), None);
        // Lower case, spaces, other punctuation.
        assert_eq!(name_error("abc"), Some(m::ASSET_NAME_ERROR));
        assert_eq!(name_error("AB CD"), Some(m::ASSET_NAME_ERROR));
        assert_eq!(name_error("AB-CD"), Some(m::ASSET_NAME_ERROR));
        // Reserved: its own sentence.
        for n in ["RTM", "RAPTOREUM", "WRTM", "RTMCOIN"] {
            assert_eq!(name_error(n), Some(m::ASSET_NAME_RESERVED_ERROR));
        }
        // Empty: not an error (Review stays off on the empty check).
        assert_eq!(name_error(""), None);
    }

    #[test]
    fn amount_mints_decimals_tables() {
        assert_eq!(amount_error("1"), None);
        assert_eq!(amount_error("21000000000"), None);
        assert_eq!(amount_error("0"), Some(m::ASSET_AMOUNT_ERROR));
        assert_eq!(amount_error("21000000001"), Some(m::ASSET_AMOUNT_ERROR));
        assert_eq!(amount_error("1.5"), Some(m::ASSET_AMOUNT_ERROR));
        assert_eq!(amount_error("-1"), Some(m::ASSET_AMOUNT_ERROR));
        assert_eq!(amount_error("99999999999999999999"), Some(m::ASSET_AMOUNT_ERROR));
        assert_eq!(amount_error(""), None);

        assert_eq!(mints_error("1"), None);
        assert_eq!(mints_error("65535"), None);
        assert_eq!(mints_error("0"), Some(m::ASSET_MINTS_ERROR));
        assert_eq!(mints_error("65536"), Some(m::ASSET_MINTS_ERROR));
        assert_eq!(mints_error(""), None);

        assert_eq!(decimals_error("0"), None);
        assert_eq!(decimals_error("8"), None);
        assert_eq!(decimals_error("9"), Some(m::ASSET_DECIMALS_ERROR));
        assert_eq!(decimals_error(""), None);

        assert_eq!(ref_hash_error(""), None);
        assert_eq!(ref_hash_error(&"q".repeat(128)), None);
        assert_eq!(ref_hash_error(&"q".repeat(129)), Some(m::ASSET_REF_HASH_ERROR));
    }

    #[test]
    fn max_supply_line_live() {
        assert_eq!(max_supply_line("", "1000", "3"), "Maximum supply: 1000 × 3 mints = 3000");
        assert_eq!(
            max_supply_line("RLTEST.5", "1000", "3"),
            "Maximum supply: 1000 × 3 mints = 3000 RLTEST.5"
        );
        // The in-range maximum (21,000,000,000 × 65,535 fits u64 comfortably).
        assert_eq!(
            max_supply_line("X", "21000000000", "65535"),
            "Maximum supply: 21000000000 × 65535 mints = 1376235000000000 X"
        );
        // Either number bad: the line is off.
        assert_eq!(max_supply_line("X", "0", "3"), "");
        assert_eq!(max_supply_line("X", "1000", "65536"), "");
        assert_eq!(max_supply_line("X", "1000", ""), "");
    }

    /// The repo's mainnet test vector (the VM's default network parses
    /// against it; the row labels do the distinguishing).
    const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

    fn choice(label: Option<&str>, imported: bool) -> AssetOwnerChoice {
        AssetOwnerChoice {
            address: rl_core::Address::parse(MAINNET_ADDR, &rl_core::Params::MAINNET)
                .expect("test vector"),
            label: label.map(str::to_owned),
            first: label.is_some_and(|l| l == FIRST_ADDRESS),
            imported,
        }
    }

    #[test]
    fn request_maps_the_form() {
        let mut vm = AssetCreateVm::new();
        vm.name_edited("RLTEST.5");
        vm.decimals_edited("2");
        vm.amount_edited("1000");
        vm.mints_edited("3");
        vm.reference_hash_edited("ipfs://x");
        vm.updatable_set(true);
        vm.choices = vec![
            choice(Some("Your first address"), false),
            choice(Some("Backup wallet"), true),
        ];
        vm.owner_sel = Some(OwnerSel::Row(1));
        vm.target_sel = TargetSel::Other;
        vm.outside_address = MAINNET_ADDR.to_owned();
        let req = vm.build_request();
        assert_eq!(req.name, "RLTEST.5");
        assert_eq!(req.decimals, 2);
        assert_eq!(req.amount_per_mint, 1000);
        assert_eq!(req.max_mints, 3);
        assert!(req.updatable);
        assert_eq!(req.reference_hash, "ipfs://x");
        assert_eq!(req.owner, OwnerChoice::Address(MAINNET_ADDR.to_owned()));
        assert_eq!(req.target, TargetChoice::Address(MAINNET_ADDR.to_owned()));
    }

    #[test]
    fn review_off_while_any_field_is_bad() {
        let mut vm = AssetCreateVm::new();
        vm.owner_sel = Some(OwnerSel::Row(0));
        // Nothing entered: off.
        assert!(!vm.review_enabled());
        vm.name_edited("RLTEST.5");
        vm.decimals_edited("2");
        vm.amount_edited("0"); // bad: 0
        vm.mints_edited("3");
        assert!(!vm.review_enabled());
        vm.amount_edited("1000");
        assert!(vm.review_enabled());
        // An outside target that is empty or invalid: off.
        vm.target_sel = TargetSel::Other;
        assert!(!vm.review_enabled());
        vm.outside_address_edited("nope");
        assert!(!vm.review_enabled());
    }

    #[test]
    fn review_fires_the_request_and_the_popup_gates_the_outside() {
        let mut vm = AssetCreateVm::new();
        vm.name_edited("RLTEST.5");
        vm.decimals_edited("2");
        vm.amount_edited("1000");
        vm.mints_edited("3");
        vm.owner_sel = Some(OwnerSel::New);
        // Outside, unconfirmed: the popup opens, nothing fires.
        vm.target_sel = TargetSel::Other;
        vm.outside_address_edited(MAINNET_ADDR);
        assert!(vm.review_requested().is_none());
        assert!(vm.popup_open);
        // Cancel: still gated.
        vm.outside_popup_cancel();
        assert!(!vm.popup_open);
        assert!(vm.review_requested().is_none());
        assert!(vm.popup_open);
        // Confirm: the press continues and the request fires.
        vm.outside_popup_confirm();
        let req = vm.review_requested();
        assert!(req.is_some());
        assert!(!vm.popup_open);
        assert!(vm.in_flight);
    }

    #[test]
    fn refusal_stays_inline_and_reenables() {
        let mut vm = AssetCreateVm::new();
        vm.name_edited("RLTEST.5");
        vm.decimals_edited("2");
        vm.amount_edited("1000");
        vm.mints_edited("3");
        vm.owner_sel = Some(OwnerSel::New);
        assert!(vm.review_requested().is_some());
        assert!(vm.in_flight);
        assert!(!vm.review_enabled());
        vm.apply_result(AssetCreateResult::Draft(Err(CoreError::Other(
            "Not enough RTM. You need 100 RTM for the fee.".to_owned(),
        ))));
        assert!(!vm.in_flight);
        assert_eq!(
            vm.refusal,
            "Not enough RTM. You need 100 RTM for the fee."
        );
        // The form is intact: Review goes back on.
        assert!(vm.review_enabled());
    }

    #[test]
    fn owner_rows_default_to_the_first_and_flag_imported() {
        let mut vm = AssetCreateVm::new();
        vm.apply_result(AssetCreateResult::OwnerChoices(Ok(vec![
            choice(Some("Your first address"), false),
            choice(Some("Backup wallet"), true),
        ])));
        assert_eq!(vm.owner_sel, Some(OwnerSel::Row(0)));
        assert!(vm.new_address_available());
        let v = vm.view();
        assert_eq!(v.imported_warning, "");
        vm.owner_picked(1);
        assert_eq!(vm.view().imported_warning, m::ASSET_IMPORTED_OWNER_WARNING);
        assert_eq!(
            vm.view().owner_rows[0],
            "Your first address · R9vME8…HW4Ubu"
        );
    }

    #[test]
    fn imported_only_wallet_has_no_new_address() {
        let mut vm = AssetCreateVm::new();
        vm.apply_result(AssetCreateResult::OwnerChoices(Ok(vec![choice(
            Some("Your first address"),
            true,
        )])));
        assert!(!vm.new_address_available());
        vm.new_address_pressed();
        assert_eq!(vm.owner_sel, Some(OwnerSel::Row(0)));
    }
}
