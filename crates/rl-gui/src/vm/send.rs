//! The Send screen view model (P5-A3-1): the form state and validation.
//!
//! The screen (`ui/screens/send.slint`) is layout + bindings; every rule
//! lives here with unit tests (PLAN §7 rule 1). The data division:
//!
//! - **Address** — validity comes from the same parser rl-cli uses
//!   (`rl_primitives::address::Address::parse` with the chain's `Params`,
//!   so mainnet vs regtest prefixes follow `CoreConfig.network`). A pasted
//!   `raptoreum:` URI fills address, amount and label (decision 1) — the
//!   parse/build shapes live in [`uri`] (a sibling file, `src/vm/uri.rs`,
//!   attached via `#[path]` so this card does not touch `vm/mod.rs`).
//! - **Amount** — RTM (plain decimal, up to 8 places, the same rules the
//!   CLI's `parse_asset_amount` enforces) or fiat (toggle; fiat only when a
//!   price exists — decision 2). Fiat → sats rounds **half up** at the
//!   price shown, and the RTM result is displayed under the fiat field.
//!   **Max** sends `SendAmount::Max`: Core sizes it, the GUI never does
//!   coin or fee math.
//! - **Fee** — presets from `rl_core::FEE_PRESETS_SAT_PER_VB` (economy 1,
//!   normal 2, priority 5 sat/vB); **Normal sends `None`** so the wallet
//!   default applies; custom is 1..=1000 sat/vB (decision 3).
//! - **Next** — enabled only with a valid address AND a valid amount
//!   (decision 4); `SendVm::build_request` produces the frozen
//!   `SendRequest` P5-A3-2's sheet confirms via `Core::draft_send`.
//!
//! The balance and the price are pushed in by the caller
//! (`set_spendable` / `apply_price` — P5-A3-2 wires the `Core` calls);
//! this VM holds no handles, so every rule is unit-testable node-less.

use crate::App;
use crate::SendForm; // app.slint re-exports it (one line, scope grant 11-10)
use rl_core::api::{FiatPrice, SendAmount, SendRequest};
use rl_core::{Address, Chain, Params};
use slint::ComponentHandle;
use slint::SharedString;
use std::rc::Rc;
use std::sync::Mutex;

/// `raptoreum:` URI parse and build (the card owns `src/vm/uri.rs`; it is
/// attached here as a child module via `#[path]` so `vm/mod.rs` — owned by
/// the shell card — stays untouched).
#[path = "uri.rs"]
pub mod uri;

/// The fee preset the form shows (decision 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FeePreset {
    /// 1 sat/vB (`FEE_PRESETS_SAT_PER_VB[0]`).
    Economy,
    /// 2 sat/vB (`FEE_PRESETS_SAT_PER_VB[1]`); sends `None` — the wallet
    /// default fee applies.
    #[default]
    Normal,
    /// 5 sat/vB (`FEE_PRESETS_SAT_PER_VB[2]`).
    Priority,
    /// A user-typed rate, 1..=1000 sat/vB.
    Custom,
}

impl FeePreset {
    /// The preset's sat/vB rate (`Custom` carries its own, validated in the VM).
    #[must_use]
    pub const fn rate(self) -> Option<u32> {
        match self {
            FeePreset::Economy => Some(rl_core::api::FEE_PRESETS_SAT_PER_VB[0]),
            FeePreset::Normal => Some(rl_core::api::FEE_PRESETS_SAT_PER_VB[1]),
            FeePreset::Priority => Some(rl_core::api::FEE_PRESETS_SAT_PER_VB[2]),
            FeePreset::Custom => None,
        }
    }

    /// The line shown under the preset row.
    #[must_use]
    pub fn rate_text(self, custom_rate: u32) -> String {
        match self {
            FeePreset::Normal => "Wallet default".to_owned(),
            p => format!("{} sat/vB", p.rate().unwrap_or(custom_rate)),
        }
    }
}

/// The amount field's mode (decision 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AmountMode {
    /// Plain RTM decimal (the default).
    #[default]
    Rtm,
    /// Fiat at the shown price; only reachable while a price exists.
    Fiat,
}

/// The send form (P5-A3-1). All validation is synchronous and pure — the
/// screen pushes raw text through the `set_*` methods and reads back the
/// error lines, the `next` flag and (when valid) the request.
#[derive(Debug)]
pub struct SendVm {
    /// The chain the wallet runs on (mainnet vs regtest address prefixes).
    params: Params,
    /// The accepted address text ("" = unfilled or invalid).
    address: String,
    /// The error line under the address field ("" = none).
    address_error: String,
    /// The raw amount text (RTM in `Rtm` mode, fiat in `Fiat` mode).
    amount: String,
    /// The error line under the amount field ("" = none).
    amount_error: String,
    /// The mode toggle (fiat only while a price exists).
    mode: AmountMode,
    /// The RTM price in the wallet's fiat currency (fiat gate + rounding).
    price: Option<FiatPrice>,
    /// Max spend everything (`SendAmount::Max`; the amount field goes idle).
    max: bool,
    /// The chosen fee preset.
    preset: FeePreset,
    /// The custom rate (meaningful only while `preset == Custom`; 1..=1000).
    custom_rate: u32,
    /// The error line under the custom fee field ("" = ok).
    custom_error: String,
    /// The label for the destination (the URI's `label` param, or typed).
    label: String,
    /// Spendable sats (`Balances.confirmed_sats`); `None` = not fetched yet.
    spendable: Option<u64>,
    /// A `draft_send` is in flight (the Next button's double-send guard).
    in_flight: bool,
    /// A pasted `raptoreum:` URI just filled address/amount/label — [`sync`]
    /// pushes those values into the fields once (the field text diverged: it
    /// still holds the URI the user pasted).
    uri_filled: bool,
}

impl SendVm {
    /// A fresh form on `chain` (the address prefixes follow `CoreConfig.network`).
    #[must_use]
    pub fn new(chain: Chain) -> Self {
        Self {
            params: match chain {
                Chain::Mainnet => Params::MAINNET,
                Chain::Regtest => Params::REGTEST,
            },
            address: String::new(),
            address_error: String::new(),
            amount: String::new(),
            amount_error: String::new(),
            mode: AmountMode::default(),
            price: None,
            max: false,
            preset: FeePreset::default(),
            custom_rate: 1,
            custom_error: String::new(),
            label: String::new(),
            spendable: None,
            in_flight: false,
            uri_filled: false,
        }
    }

    // ------------------------------------------------------------------
    // address (decision 1)

    /// Set the address field. A `raptoreum:` URI fills address, amount and
    /// label; anything else is parsed as a plain address. Returns the error
    /// line ("" = accepted).
    pub fn set_address(&mut self, text: &str) -> &str {
        let text = text.trim();
        if let Some(_tail) = text.strip_prefix("raptoreum:") {
            self.apply_uri(text);
        } else if text.is_empty() {
            self.address.clear();
            self.address_error.clear();
        } else if let Err(e) = Address::parse(text, &self.params) {
            self.address = String::new();
            self.address_error = format!("Invalid address: {e}");
        } else {
            self.address = text.to_owned();
            self.address_error.clear();
        }
        &self.address_error
    }

    /// Apply a pasted `raptoreum:` URI (decision 1): the URI's address is
    /// validated, its `amount` fills the amount field (switching to RTM
    /// mode — a URI's amount is RTM) and its `label` fills the label.
    fn apply_uri(&mut self, uri_text: &str) {
        match uri::parse(uri_text, &self.params) {
            Ok(p) => {
                self.address = p.address.clone();
                self.address_error.clear();
                if let Some(a) = p.amount {
                    self.mode = AmountMode::Rtm;
                    self.amount = a;
                    self.revalidate_amount();
                }
                if let Some(l) = p.label {
                    self.label = l;
                }
                // The field held the pasted URI — the parsed values must be
                // pushed in by the next `sync`.
                self.uri_filled = true;
            }
            Err(e) => {
                self.address = String::new();
                self.address_error = e;
            }
        }
    }

    /// The accepted address text ("" = unfilled or invalid).
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The address error line ("" = none).
    #[must_use]
    pub fn address_error(&self) -> &str {
        &self.address_error
    }

    // ------------------------------------------------------------------
    // amount (decision 2)

    /// Set the amount field per the current mode and revalidate.
    pub fn set_amount(&mut self, text: &str) {
        self.amount = text.to_owned();
        self.revalidate_amount();
    }

    /// Revalidate the amount text against the mode, price and balance.
    fn revalidate_amount(&mut self) {
        self.amount_error.clear();
        if self.max || self.amount.trim().is_empty() {
            return; // empty = unfilled (neutral); max ignores the text
        }
        if let Err(e) = self.amount_sats_result() {
            self.amount_error = e;
        }
    }

    /// The amount as sats for the current text and mode.
    fn amount_sats_result(&self) -> Result<u64, String> {
        let text = self.amount.trim();
        if self.max {
            return Ok(0);
        }
        if text.is_empty() {
            return Err("Enter an amount".into());
        }
        let sats = match self.mode {
            AmountMode::Fiat => {
                let Some(p) = &self.price else {
                    return Err("No price available".into());
                };
                fiat_to_sats(text, p.price)
                    .ok_or_else(|| format!("'{text}' is not a valid amount"))?
            }
            AmountMode::Rtm => parse_rtm_to_sats(text)?,
        };
        if sats == 0 {
            return Err("Amount must be more than zero".into());
        }
        if let Some(spent) = self.spendable.filter(|&s| sats > s) {
            return Err(format!("More than your balance ({})", format_rtm(spent)));
        }
        Ok(sats)
    }

    /// The amount field's text ("" = unfilled).
    #[must_use]
    pub fn amount(&self) -> &str {
        &self.amount
    }

    /// The amount error line ("" = none).
    #[must_use]
    pub fn amount_error(&self) -> &str {
        &self.amount_error
    }

    /// The mode (fiat is only settable while a price exists).
    #[must_use]
    pub fn mode(&self) -> AmountMode {
        self.mode
    }

    /// Toggle the amount mode. Fiat engages only while a price exists;
    /// without one the mode stays (or returns) RTM and the field says why.
    /// Returns the mode after the attempt.
    #[must_use]
    pub fn set_mode(&mut self, mode: AmountMode) -> AmountMode {
        if mode == AmountMode::Fiat && self.price.is_none() {
            self.mode = AmountMode::Rtm;
            self.amount_error = "No price available".into();
        } else {
            self.mode = mode;
            self.revalidate_amount();
        }
        self.mode
    }

    /// The RTM equivalent of the current fiat text, shown under the field
    /// ("" = nothing to show).
    #[must_use]
    pub fn fiat_rtm_text(&self) -> String {
        if self.mode != AmountMode::Fiat || self.max {
            return String::new();
        }
        match self.amount_sats_result() {
            Ok(0) => String::new(),
            Ok(sats) => format!("{sats} sats · {}", format_rtm(sats)),
            Err(_) => String::new(),
        }
    }

    /// Switch to Max (decision 2): the amount field goes idle and Core
    /// sizes the sweep; the error line clears either way.
    pub fn set_max(&mut self, on: bool) {
        self.max = on;
        self.revalidate_amount();
    }

    /// Max is on (the request sends `SendAmount::Max`).
    #[must_use]
    pub fn is_max(&self) -> bool {
        self.max
    }

    // ------------------------------------------------------------------
    // price and balance (pushed in by the caller — P5-A3-2)

    /// A fresh price (from `Core::fiat_price`); `None` disengages fiat.
    pub fn apply_price(&mut self, price: Option<FiatPrice>) {
        let none = price.is_none();
        self.price = price;
        if none && self.mode == AmountMode::Fiat {
            self.mode = AmountMode::Rtm;
            self.amount_error = "No price available".into();
        } else {
            self.revalidate_amount();
        }
    }

    /// The current price (`None` = the toggle is off or unfetched).
    #[must_use]
    pub fn price(&self) -> Option<&FiatPrice> {
        self.price.as_ref()
    }

    /// The spendable balance (`Balances.confirmed_sats`).
    pub fn set_spendable(&mut self, sats: u64) {
        self.spendable = Some(sats);
        self.revalidate_amount();
    }

    /// The spendable balance as RTM text ("" until fetched).
    #[must_use]
    pub fn spendable_text(&self) -> String {
        self.spendable.map(format_rtm).unwrap_or_default()
    }

    // ------------------------------------------------------------------
    // fee (decision 3)

    /// The chosen preset.
    #[must_use]
    pub fn preset(&self) -> FeePreset {
        self.preset
    }

    /// Choose a preset (custom keeps its last rate; the custom error only
    /// reports while custom is active).
    pub fn set_preset(&mut self, preset: FeePreset) {
        self.preset = preset;
        if preset != FeePreset::Custom {
            self.custom_error.clear();
        }
    }

    /// Set the custom rate text (parsed 1..=1000). Returns the error line.
    pub fn set_custom_rate(&mut self, text: &str) -> &str {
        match text.trim().parse::<u32>() {
            Ok(n) if (1..=1000).contains(&n) => {
                self.custom_rate = n;
                self.custom_error.clear();
            }
            _ => {
                self.custom_error = "Fee must be 1–1000 sat/vB".into();
            }
        }
        &self.custom_error
    }

    /// The custom rate's error line ("" = ok).
    #[must_use]
    pub fn custom_error(&self) -> &str {
        &self.custom_error
    }

    /// The line under the preset row (the rate, or "Wallet default").
    #[must_use]
    pub fn rate_text(&self) -> String {
        self.preset.rate_text(self.custom_rate)
    }

    /// The `fee_rate_sats_per_vb` for [`Self::build_request`]: **Normal
    /// sends `None`** (the wallet default applies), the named presets their
    /// exact rates; custom only when its rate is valid (decision 3).
    #[must_use]
    pub fn request_fee_rate(&self) -> Option<u32> {
        match self.preset {
            FeePreset::Normal => None,
            FeePreset::Custom => (self.custom_error.is_empty()).then_some(self.custom_rate),
            other => other.rate(),
        }
    }

    // ------------------------------------------------------------------
    // label + next (decision 4)

    /// The label field (the URI's `label` param lands here too).
    pub fn set_label(&mut self, text: &str) {
        self.label = text.to_owned();
    }

    /// The label text.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Next is enabled only with a valid address AND a valid amount (max
    /// counts as a valid amount), while nothing is in flight.
    #[must_use]
    pub fn can_next(&self) -> bool {
        if self.in_flight {
            return false;
        }
        if self.address.is_empty() || !self.address_error.is_empty() {
            return false;
        }
        if !self.max && (self.amount.trim().is_empty() || !self.amount_error.is_empty()) {
            return false;
        }
        true
    }

    /// The `SendRequest` when the form is complete (`None` = not yet).
    ///
    /// Max sends `SendAmount::Max` (Core sizes it — the GUI does no coin or
    /// fee math); the fee is the preset's exact rate, or `None` for Normal
    /// (decision 3).
    #[must_use]
    pub fn build_request(&self) -> Option<SendRequest> {
        if !self.can_next() {
            return None;
        }
        let to = Address::parse(&self.address, &self.params).ok()?;
        let amount = if self.max {
            SendAmount::Max
        } else {
            SendAmount::Sats(self.amount_sats_result().ok()?)
        };
        let label = self.label.trim();
        Some(SendRequest {
            to,
            amount,
            label: (!label.is_empty()).then(|| label.to_owned()),
            fee_rate_sats_per_vb: self.request_fee_rate(),
            future: None,
        })
    }

    /// A `draft_send` was fired (Next stays disabled — the double-send
    /// guard, cookbook pattern 24).
    pub fn begin_draft(&mut self) {
        self.in_flight = true;
    }

    /// The `draft_send` result landed; the form keeps its values so the
    /// sheet (P5-A3-2) can confirm or the user can retry.
    pub fn end_draft(&mut self) {
        self.in_flight = false;
    }

    /// A draft is in flight (Next disabled).
    #[must_use]
    pub fn draft_in_flight(&self) -> bool {
        self.in_flight
    }
}

// ---------------------------------------------------------------------------
// Slint wiring (the lock screen's pattern — src/vm/mod.rs's `wire`)

/// The fee preset's index on the form (0 economy · 1 normal · 2 priority ·
/// 3 custom — the order of `SendForm.preset-index` in ui/screens/send.slint).
fn preset_index(preset: FeePreset) -> i32 {
    match preset {
        FeePreset::Economy => 0,
        FeePreset::Normal => 1,
        FeePreset::Priority => 2,
        FeePreset::Custom => 3,
    }
}

/// The preset a preset-row click selected (out of range = ignore).
fn preset_from_index(index: i32) -> Option<FeePreset> {
    match index {
        0 => Some(FeePreset::Economy),
        1 => Some(FeePreset::Normal),
        2 => Some(FeePreset::Priority),
        3 => Some(FeePreset::Custom),
        _ => None,
    }
}

/// Push every VM state the screen renders onto the `SendForm` global
/// (errors, fiat state, preset row, rate line, spendable line, the Next
/// gate).
///
/// Field values are pushed only right after a URI fill: otherwise the
/// two-way bindings already hold the same text, and an invalid address must
/// not clear what the user typed (the VM keeps `""` for it, the field keeps
/// the raw text — the error line does the talking). Out-of-band VM changes
/// (`apply_price`, `set_spendable`) don't push themselves — the caller syncs
/// once after they land (production: when the `Core` snapshot arrives;
/// tests: directly).
pub fn sync(app: &App, vm: &mut SendVm) {
    let g = app.global::<SendForm>();
    if vm.uri_filled {
        g.set_address_value(vm.address().into());
        g.set_amount_value(vm.amount().into());
        g.set_label_value(vm.label().into());
        vm.uri_filled = false;
    }
    // A refused fiat toggle snaps back (`set_mode` returns Rtm without a
    // price — the global was already flipped by the two-way binding).
    g.set_fiat_mode(vm.mode() == AmountMode::Fiat);
    g.set_address_error(vm.address_error().into());
    g.set_amount_error(vm.amount_error().into());
    g.set_fiat_available(vm.price().is_some());
    g.set_fiat_result(vm.fiat_rtm_text().into());
    g.set_preset_index(preset_index(vm.preset()));
    g.set_rate_text(vm.rate_text().into());
    g.set_custom_error(vm.custom_error().into());
    g.set_spendable_text(vm.spendable_text().into());
    g.set_next_enabled(vm.can_next());
}

/// Hook the `SendForm` global's callbacks to the VM: every user edit reaches
/// the VM and `sync` pushes the result state back. The closures capture only
/// the shared VM — never the window — so the callback table does not pin the
/// app (cookbook pattern 3/4 wiring; poison recovery like vm/mod.rs's
/// `with_vm`).
///
/// `next-pressed` builds the request and starts a draft (the double-send
/// guard — Next stays disabled while `in_flight`). P5-A3-2 replaces this
/// handler with the real `Core::draft_send` + sheet.
///
/// Concrete over the app root: `ComponentHandle::global` is bound to its
/// component (`T: Global<'a, Self>`), so it cannot be generic — the test
/// window drives the same `App` at route 9 (the send screen), and P5-A3-2
/// calls this from the app bootstrap.
pub fn wire(app: &Rc<App>, vm: &Rc<Mutex<SendVm>>) {
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_address_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_address(text.as_str());
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_amount_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_amount(text.as_str());
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_label_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_label(text.as_str());
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_custom_rate_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_custom_rate(text.as_str());
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_fiat_toggled(move |on: bool| {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        let _ = guard.set_mode(if on {
            AmountMode::Fiat
        } else {
            AmountMode::Rtm
        }); // the resulting mode is synced below
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_max_toggled(move |on: bool| {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        guard.set_max(on);
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_preset_changed(move |index: i32| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(p) = preset_from_index(index) {
                guard.set_preset(p);
            }
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_next_pressed(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        if guard.build_request().is_some() {
            guard.begin_draft();
        }
        sync(&a, &mut guard);
    });
}

// ---------------------------------------------------------------------------
// amount parsing (the CLI's `parse_asset_amount` rules, RTM scale ×10^8)

/// Parse a plain RTM decimal (`1.5`, `3`, `0.00000001`) into sats
/// (value × 10^8). Same rules as the CLI's `parse_asset_amount`: up to 8
/// decimal places, digits only, overflow refused.
pub fn parse_rtm_to_sats(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if int_part.is_empty() && frac_part.is_empty() {
        return Err("amount is empty".into());
    }
    if !digits(int_part) || !digits(frac_part) {
        return Err(format!("'{s}' is not a plain decimal number"));
    }
    if frac_part.len() > 8 {
        return Err(format!("'{s}' has more than 8 decimal places"));
    }
    let int: u128 = int_part
        .parse()
        .map_err(|_| format!("'{s}' is too large"))?;
    let frac: u128 = if frac_part.is_empty() {
        0
    } else {
        let padded = format!("{frac_part:0<8}");
        padded.parse().unwrap_or(0)
    };
    let base = int
        .checked_mul(10u128.pow(8))
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| format!("'{s}' is too large"))?;
    u64::try_from(base).map_err(|_| format!("'{s}' is too large"))
}

/// Parse a fiat amount (same decimal shape, ≤ 8 places) into integer units
/// at 10^-8 scale — the fixed-point input for [`fiat_to_sats`].
pub fn parse_fiat_units(s: &str) -> Result<u128, String> {
    let s = s.trim();
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if int_part.is_empty() && frac_part.is_empty() {
        return Err("amount is empty".into());
    }
    if !digits(int_part) || !digits(frac_part) {
        return Err(format!("'{s}' is not a plain decimal number"));
    }
    if frac_part.len() > 8 {
        return Err(format!("'{s}' has more than 8 decimal places"));
    }
    let int: u128 = int_part
        .parse()
        .map_err(|_| format!("'{s}' is too large"))?;
    let frac: u128 = if frac_part.is_empty() {
        0
    } else {
        let padded = format!("{frac_part:0<8}");
        padded.parse().unwrap_or(0)
    };
    int.checked_mul(10u128.pow(8))
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| format!("'{s}' is too large"))
}

/// Fiat → sats at `price` (RTM per unit of currency), **rounded half up**
/// (decision 2): `sats = round_half_up(fiat / price × 10^8)`. The fiat text
/// is first reduced to exact 10^-8 integer units, so the float step is one
/// division: `units / price` (units = fiat × 10^8, so units/price =
/// fiat/price × 10^8 exactly in real arithmetic). `None` on bad input, a
/// non-positive price, or a result beyond u64.
#[must_use]
pub fn fiat_to_sats(fiat: &str, price: f64) -> Option<u64> {
    let units = parse_fiat_units(fiat).ok()?;
    if !price.is_finite() || price <= 0.0 {
        return None;
    }
    let value = units as f64 / price;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    // Half up (x ≥ 0): Rust's `round` is half away from zero.
    let rounded = value.round();
    if rounded > u64::MAX as f64 {
        return None;
    }
    Some(rounded as u64)
}

/// Format sats as RTM, trimming trailing zeros (`123456789` →
/// `1.23456789`, `200000000` → `2`) — the display form for balances and the
/// fiat result.
#[must_use]
pub fn format_rtm(sats: u64) -> String {
    let int = sats / 100_000_000;
    let frac = sats % 100_000_000;
    if frac == 0 {
        int.to_string()
    } else {
        let mut f = format!("{frac:08}");
        while f.ends_with('0') {
            f.pop();
        }
        format!("{int}.{f}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A fixed 20-byte key hash (all 0x07) — mainnet prefix 60 / regtest
    // prefix 140 (base58Check, verified by Address::parse in the tests).
    const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";
    const REGTEST_ADDR: &str = "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns";

    /// A valid address for `chain` (same key hash, per-chain prefixes).
    fn valid_addr(chain: Chain) -> &'static str {
        match chain {
            Chain::Mainnet => MAINNET_ADDR,
            Chain::Regtest => REGTEST_ADDR,
        }
    }

    #[test]
    fn address_validation_follows_the_network() {
        let m = valid_addr(Chain::Mainnet);
        let r = valid_addr(Chain::Regtest);
        assert_ne!(m, r, "different prefixes, different strings");

        let mut vm = SendVm::new(Chain::Mainnet);
        assert_eq!(vm.set_address(m), "");
        assert_eq!(vm.address(), m);
        // The same key hash on the wrong chain: invalid prefix.
        assert!(!vm.set_address(r).is_empty());
        assert_eq!(vm.address(), "", "an invalid address is not kept");

        let mut vmt = SendVm::new(Chain::Regtest);
        assert_eq!(vmt.set_address(r), "");
        assert!(!vmt.set_address(m).is_empty());
    }

    #[test]
    fn uri_paste_fills_address_amount_and_label() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        let uri = format!("raptoreum:{r}?amount=1.5&label=rent&message=hi");
        assert_eq!(vm.set_address(&uri), "");
        assert_eq!(vm.address(), r);
        assert_eq!(vm.amount(), "1.5");
        assert_eq!(vm.label(), "rent");
        assert_eq!(vm.mode(), AmountMode::Rtm, "a URI amount is RTM");
        // The unknown `message` param is ignored (no error, no field).
        assert_eq!(vm.amount_error(), "");
    }

    #[test]
    fn uri_bad_scheme_or_bad_amount_rejected() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(!vm.set_address("bitcoin:abc").is_empty(), "wrong scheme");
        assert!(!vm.set_address("raptoreum:").is_empty(), "no address");
        assert!(
            !vm.set_address("raptoreum:xyz?amount=-1").is_empty(),
            "bad amount"
        );
        assert!(
            !vm.set_address("raptoreum:xyz?amount=1.2.3").is_empty(),
            "not a decimal"
        );
        assert_eq!(vm.address(), "");
    }

    #[test]
    fn rtm_amount_round_trips_like_the_cli() {
        assert_eq!(parse_rtm_to_sats("1").expect("ok"), 100_000_000);
        assert_eq!(parse_rtm_to_sats("1.5").expect("ok"), 150_000_000);
        assert_eq!(parse_rtm_to_sats("0.00000001").expect("ok"), 1);
        assert_eq!(parse_rtm_to_sats(" 3 ").expect("ok"), 300_000_000);
        for bad in ["", "-1", "1.2.3", "abc", "0.000000001", "999999999999"] {
            assert!(parse_rtm_to_sats(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn amount_zero_and_empty_differ() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_amount("");
        assert_eq!(vm.amount_error(), "", "empty = unfilled, neutral");
        assert!(!vm.can_next());
        vm.set_amount("0");
        assert_eq!(vm.amount_error(), "Amount must be more than zero");
        assert!(!vm.can_next());
        vm.set_amount("1");
        assert_eq!(vm.amount_error(), "");
        assert!(vm.can_next());
    }

    #[test]
    fn too_much_is_rejected_against_the_balance() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(150_000_000);
        vm.set_amount("1.5");
        assert_eq!(vm.amount_error(), "");
        vm.set_amount("1.6");
        assert_eq!(vm.amount_error(), "More than your balance (1.5)");
        assert!(!vm.can_next());
        vm.set_amount("1.5");
        assert_eq!(vm.amount_error(), "");
        assert!(vm.can_next());
    }

    #[test]
    fn max_sends_sendamount_max_and_ignores_text() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(1);
        vm.set_amount("999999");
        assert!(!vm.can_next(), "without Max, the huge amount is invalid");
        vm.set_max(true);
        assert_eq!(vm.amount_error(), "", "Max clears the error");
        assert!(vm.can_next());
        let req = vm.build_request().expect("request");
        assert_eq!(req.amount, SendAmount::Max);
    }

    #[test]
    fn fiat_requires_a_price_and_rounds_half_up() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        // No price: fiat is refused, the mode stays RTM.
        assert_eq!(vm.set_mode(AmountMode::Fiat), AmountMode::Rtm);
        assert_eq!(vm.amount_error(), "No price available");

        vm.apply_price(Some(FiatPrice {
            price: 0.25,
            currency: "usd".into(),
        }));
        assert_eq!(vm.set_mode(AmountMode::Fiat), AmountMode::Fiat);
        vm.set_amount("1"); // $1 at 0.25 → exactly 4 RTM
        assert_eq!(vm.amount_error(), "");
        assert_eq!(vm.fiat_rtm_text(), "400000000 sats · 4");
        let req = vm.build_request().expect("request");
        assert_eq!(req.amount, SendAmount::Sats(400_000_000));

        // Many-decimal price: $1 at 0.00001234 → 81037.27714748… RTM →
        // 8 103 727 714 748.78… sats → half-up 8 103 727 714 749.
        vm.apply_price(Some(FiatPrice {
            price: 0.00001234,
            currency: "usd".into(),
        }));
        vm.set_amount("1");
        assert_eq!(fiat_to_sats("1", 0.00001234), Some(8_103_727_714_749));
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::Sats(8_103_727_714_749)
        );

        // A price vanishing mid-form disengages fiat.
        vm.apply_price(None);
        assert_eq!(vm.mode(), AmountMode::Rtm);
        assert_eq!(vm.amount_error(), "No price available");
    }

    #[test]
    fn fiat_half_up_at_true_half_sats() {
        // units/price landing exactly on x.5 (x.5 is exact in binary):
        assert_eq!(fiat_to_sats("0.00000025", 10.0), Some(3), "2.5 → 3");
        assert_eq!(fiat_to_sats("0.00000015", 10.0), Some(2), "1.5 → 2");
        assert_eq!(fiat_to_sats("0.00000014", 10.0), Some(1), "1.4 → 1");
        assert_eq!(fiat_to_sats("0.00000004", 10.0), Some(0), "0.4 → 0");
    }

    #[test]
    fn fiat_bad_input_refused() {
        assert_eq!(fiat_to_sats("abc", 0.25), None);
        assert_eq!(fiat_to_sats("-1", 0.25), None);
        assert_eq!(
            fiat_to_sats("0", 0.25),
            Some(0),
            "the VM rejects zero, not this"
        );
        assert_eq!(fiat_to_sats("1", 0.0), None);
        assert_eq!(fiat_to_sats("1", f64::NAN), None);
        assert_eq!(fiat_to_sats("99999999999999999999", 0.25), None, "overflow");
    }

    #[test]
    fn fee_presets_carry_the_exact_rates() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert_eq!(vm.request_fee_rate(), None, "Normal → wallet default");
        assert_eq!(vm.rate_text(), "Wallet default");

        vm.set_preset(FeePreset::Economy);
        assert_eq!(vm.request_fee_rate(), Some(1));
        assert_eq!(vm.rate_text(), "1 sat/vB");

        vm.set_preset(FeePreset::Priority);
        assert_eq!(vm.request_fee_rate(), Some(5));
        assert_eq!(vm.rate_text(), "5 sat/vB");

        vm.set_preset(FeePreset::Custom);
        vm.set_custom_rate("7");
        assert_eq!(vm.request_fee_rate(), Some(7));
        assert_eq!(vm.rate_text(), "7 sat/vB");
        assert_eq!(vm.set_custom_rate("0"), "Fee must be 1–1000 sat/vB");
        assert_eq!(vm.set_custom_rate("1001"), "Fee must be 1–1000 sat/vB");
        assert_eq!(vm.set_custom_rate("abc"), "Fee must be 1–1000 sat/vB");
        assert_eq!(
            vm.request_fee_rate(),
            None,
            "invalid custom = no custom fee"
        );
        vm.set_custom_rate("1000");
        assert_eq!(vm.request_fee_rate(), Some(1000));
    }

    #[test]
    fn next_gates_on_address_and_amount_and_flight() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(!vm.can_next(), "empty form");
        vm.set_address(r);
        assert!(!vm.can_next(), "no amount yet");
        vm.set_amount("1");
        assert!(vm.can_next());
        vm.begin_draft();
        assert!(!vm.can_next(), "in flight");
        vm.end_draft();
        assert!(vm.can_next());
    }

    #[test]
    fn request_covers_every_decision() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_amount("2.25");
        vm.set_label("  alice ");
        vm.set_preset(FeePreset::Economy);
        let req = vm.build_request().expect("request");
        assert_eq!(req.to, Address::parse(r, &Params::REGTEST).expect("addr"));
        assert_eq!(req.amount, SendAmount::Sats(225_000_000));
        assert_eq!(req.label.as_deref(), Some("alice"));
        assert_eq!(req.fee_rate_sats_per_vb, Some(1));
        assert!(req.future.is_none());

        // Normal → None (wallet default); blank label → None.
        vm.set_preset(FeePreset::Normal);
        vm.set_label("   ");
        let req = vm.build_request().expect("request");
        assert_eq!(req.fee_rate_sats_per_vb, None);
        assert_eq!(req.label, None);
    }

    #[test]
    fn format_rtm_trims_trailing_zeros() {
        assert_eq!(format_rtm(123_456_789), "1.23456789");
        assert_eq!(format_rtm(200_000_000), "2");
        assert_eq!(format_rtm(1), "0.00000001");
        assert_eq!(format_rtm(100_000_000), "1");
        assert_eq!(format_rtm(150_000_000), "1.5");
    }
}
