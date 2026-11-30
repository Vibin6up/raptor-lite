//! The Receive screen view model (P5-B2-1, PLAN §7.2 decisions 1–2; P6-V11 —
//! Fable 015 / 038 / 062 item 9): the address the screen shows (its QR
//! symbol, the plain address with a copy icon, the amount request and the
//! label that SAVES), "New address", and "Your addresses" — the wallet's
//! receiving addresses, newest first.
//!
//! Pure state — no Slint platform: the screen binds the `Receive` global
//! (`ui/screens/receive.slint`) and [`sync_to_global`] writes it. The address
//! display form uses the wallet chain's Params ([`super::tx_detail::params_for`]).
//! The QR payload is the address string itself; an amount request (P5-B2-1b)
//! switches it to a `raptoreum:` URI built by `src/vm/send::uri` (the label
//! joins when it stands — see [`ReceiveVm::qr_payload`]). That URI is also the
//! "payment link" ([`ReceiveVm::payment_link`], 062 item 9): the link copied is
//! exactly what the QR holds.
//!
//! Data flow (PLAN §4.5): `Core::current_receive_address` /
//! `new_receive_address` / `receive_addresses` / `set_label` run on the
//! command thread through [`crate::core_handle::CoreHandle`]; the first QR
//! symbol of an address is encoded in the SAME pass (P5-B0-5) as a
//! `SharedPixelBuffer`, the only image data that may cross threads.
//!
//! Copy never happens on its own (PLAN §7 closed lane): a press fires the
//! global's callback, and the app VM writes through
//! [`crate::clipboard::Clipboard`] the text this model hands out
//! ([`ReceiveVm::address_text`], [`ReceiveVm::payment_link`],
//! [`ReceiveVm::row_address`]).

use std::cell::Cell;

use rl_core::api::{AddressSource, CoreError, ReceiveAddress};
use rl_core::{Address, Chain};
use slint::{ComponentHandle, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::clipboard::{Clipboard, ClipboardError};
use crate::{App, Receive as ReceiveGlobal, ReceiveRow};

use super::router::Screen;
use super::send::parse_rtm_to_sats;
use super::tx_detail::params_for;

/// "Your addresses" loads this many rows per page (Fable 015: like Activity).
pub const LIST_PAGE: u32 = 100;

/// One address result plus its QR symbol (P5-B0-5: encoded off the UI
/// thread, in the same command pass).
#[derive(Clone, Debug)]
pub struct ReceiveData {
    /// The address (`Core::current_receive_address` / `new_receive_address`).
    pub address: Address,
    /// The QR symbol encoding the address's display string (quiet zone
    /// included — src/qr.rs).
    pub qr: SharedPixelBuffer<Rgba8Pixel>,
    /// The address's saved own label (`Core::own_labels`, looked up in the
    /// same command pass); `None` = unlabelled.
    pub label: Option<String>,
}

/// What a "New address" press shows INSTEAD of a new address (P6-X74,
/// The owner, 11-27): the press is never a silent no-op.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewAddressPanel {
    /// No panel: the press makes an address.
    #[default]
    None,
    /// The wallet holds imported keys beside its own key chain and the
    /// warning was not acknowledged yet: new addresses come from the
    /// wallet's own keys, not the imported key, so back up first. `words`:
    /// the wallet has recovery words ("Show words" is offered).
    ImportedKeyWarning {
        /// The wallet holds recovery words.
        words: bool,
    },
    /// The wallet holds imported keys only (no key chain of its own): it
    /// cannot make new addresses — the panel says why and names the safe
    /// path (a new wallet with words, then send to it).
    NoNewAddresses,
}

impl NewAddressPanel {
    /// The panel a "New address" press shows for this wallet (pure): no
    /// chain → [`Self::NoNewAddresses`]; a chain beside imported keys,
    /// not yet acknowledged → [`Self::ImportedKeyWarning`]; else none.
    #[must_use]
    pub fn for_source(src: &AddressSource) -> Self {
        if !src.hd_chain {
            Self::NoNewAddresses
        } else if src.imported_keys && !src.imported_warning_seen {
            Self::ImportedKeyWarning { words: src.words }
        } else {
            Self::None
        }
    }

    /// The screen's `panel` value: "" / "warning" / "none".
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::ImportedKeyWarning { .. } => "warning",
            Self::NoNewAddresses => "none",
        }
    }
}

/// One receive command pass's outcome (P6-X74): an address, or — for a
/// "New address" press in a wallet holding imported keys — the panel to
/// show instead.
#[derive(Clone, Debug)]
pub enum ReceiveOutcome {
    /// The address (and its symbol and label).
    Address(ReceiveData),
    /// No address was made: show this panel.
    Panel(NewAddressPanel),
}

/// One row of "Your addresses" as the screen shows it (every string
/// formatted here — PLAN §7 rule 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    /// The label, or "No label".
    pub title: String,
    /// Whether the address has a label (the placeholder draws muted).
    pub labelled: bool,
    /// The address elided in the middle (`RM8DtKBN…Qg5UFh`).
    pub address: String,
    /// The full address (what a screen reader hears; what copy copies).
    pub address_full: String,
    /// "Unused" / "Used · 1 payment" / "Used · 3 payments".
    pub status: String,
    /// "Received 7.50 RTM" (a browsed amount, P6-X37; "" when nothing was
    /// received).
    pub meta: String,
    /// Whether part 1 shows this address.
    pub current: bool,
}

/// The receive screen view model.
pub struct ReceiveVm {
    /// The wallet's chain (set from gui.toml by `main`): the address display
    /// form (base58Check prefix / bech32 HRP).
    network: Chain,
    /// The address part 1 shows (None until the first result lands; an
    /// error keeps the previous one).
    address: Option<Address>,
    /// The QR symbol of the current payload (None until the first one
    /// encodes; a QR failure keeps the previous symbol).
    qr: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// The payload the current QR symbol encodes ("" = none).
    qr_payload: String,
    /// True while an address call is in flight ("New address" disabled).
    in_flight: bool,
    /// The amount field text (raw, as typed; "" = no request).
    amount: String,
    /// The label field text (raw, as typed): seeded with the shown
    /// address's saved label; edits fold into the URI live.
    label: String,
    /// The shown address's SAVED label ("" = none) — what the field is
    /// compared with to decide whether a commit writes (Fable 015).
    saved_label: String,
    /// "Label saved" after a successful write for the shown address.
    label_note: String,
    /// The label refusal (Core's `BadLabel` text) for the shown address.
    label_error: String,
    /// The amount validation line ("" = empty or valid).
    amount_error: String,
    /// The "New address" brake line (P5-FX-018, the owner's D7).
    new_address_error: String,
    /// The panel a "New address" press opened instead of an address
    /// (P6-X74).
    panel: NewAddressPanel,
    /// "Your addresses", newest first (`Core::receive_addresses`).
    rows: Vec<ReceiveAddress>,
    /// Whether the last page came back full (another may exist).
    more: bool,
    /// Whether a list result has landed yet (the empty line waits for it).
    list_loaded: bool,
    /// The rows changed since the last [`sync_to_global`] (the model is
    /// rebuilt only then — not on every keystroke in the fields).
    rows_dirty: Cell<bool>,
}

impl Default for ReceiveVm {
    fn default() -> Self {
        Self {
            // Matches the gui.toml default (a gui.toml-less node is mainnet).
            network: Chain::Mainnet,
            address: None,
            qr: None,
            qr_payload: String::new(),
            in_flight: false,
            amount: String::new(),
            label: String::new(),
            saved_label: String::new(),
            label_note: String::new(),
            label_error: String::new(),
            amount_error: String::new(),
            new_address_error: String::new(),
            panel: NewAddressPanel::None,
            rows: Vec::new(),
            more: false,
            list_loaded: false,
            rows_dirty: Cell::new(true),
        }
    }
}

impl ReceiveVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Receive;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (mainnet display params, no address, not busy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The wallet's chain (gui.toml): the address display form.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
        self.rows_dirty.set(true);
    }

    /// Rebuild the address rows on the next [`sync_to_global`] (P6-X37
    /// review C1: a Decimal places pick rewrites "Received 7.50 RTM" without
    /// waiting for the next address answer).
    pub fn mark_rows_dirty(&self) {
        self.rows_dirty.set(true);
    }

    /// The wallet's chain (a `Copy` out for the command-thread closure).
    #[must_use]
    pub fn network(&self) -> Chain {
        self.network
    }

    /// An address call starts (screen entry or a "New address" press) —
    /// "New address" stays disabled until it lands. A fresh request
    /// supersedes any stale brake line from an earlier refusal.
    pub fn begin_fetch(&mut self) {
        self.in_flight = true;
        self.new_address_error.clear();
        self.panel = NewAddressPanel::None;
    }

    /// A "New address" press landed as a panel instead of an address
    /// (P6-X74): the call is over ("New address" stays disabled while the
    /// panel asks).
    pub fn show_panel(&mut self, panel: NewAddressPanel) {
        self.in_flight = false;
        self.panel = panel;
    }

    /// Close the "New address" panel (Cancel / OK, a backup button, or the
    /// screen was entered again).
    pub fn close_panel(&mut self) {
        self.panel = NewAddressPanel::None;
    }

    /// The open "New address" panel ([`NewAddressPanel::None`] = none).
    #[must_use]
    pub fn panel(&self) -> NewAddressPanel {
        self.panel
    }

    /// Apply one address outcome — exactly what the command thread delivers
    /// (Ok: the address + its symbol + its saved label; Err: the previous
    /// state stays, the app VM toasts — EXCEPT the 20-unused brake,
    /// P5-FX-018: the screen explains itself in its error line).
    ///
    /// Returns `true` when a `TooManyUnused` refusal was surfaced in the
    /// screen's error line (the caller must NOT toast it).
    pub fn apply_receive(&mut self, res: Result<ReceiveData, CoreError>) -> bool {
        self.in_flight = false;
        match res {
            Ok(data) => {
                self.new_address_error.clear();
                let bare = data.address.display(params_for(self.network));
                self.show(data.address, data.label.unwrap_or_default());
                self.rebuild_qr(Some((data.qr, bare)));
                false
            }
            Err(CoreError::TooManyUnused { .. }) => {
                self.new_address_error = crate::i18n::tr(
                    "You already have 20 unused addresses: share one of those, or wait for a payment.",
                )
                .into_owned();
                true
            }
            Err(_) => false, // the app VM toasts (previous state stays)
        }
    }

    /// Make `address` the one part 1 shows, with its saved label in the
    /// label field (Fable 015: the field IS the address's label).
    fn show(&mut self, address: Address, saved: String) {
        self.address = Some(address);
        self.label = saved.clone();
        self.saved_label = saved;
        self.label_note.clear();
        self.label_error.clear();
        self.rows_dirty.set(true);
    }

    /// A row's body (or its edit icon) was pressed: show that address in
    /// part 1 — its QR, its label (Fable 015). The QR is encoded here (a
    /// small, cheap encode). `false` when the index is stale.
    pub fn select_row(&mut self, index: usize) -> bool {
        let Some(row) = self.rows.get(index) else {
            return false;
        };
        let (address, label) = (row.address.clone(), row.label.clone().unwrap_or_default());
        self.show(address, label);
        self.rebuild_qr(None);
        true
    }

    /// The address part 1 shows, plain ("" when none — the screen renders
    /// its placeholder line instead). The copy icon copies THIS (038).
    #[must_use]
    pub fn address_text(&self) -> String {
        self.address
            .as_ref()
            .map(|a| a.display(params_for(self.network)))
            .unwrap_or_default()
    }

    /// The address part 1 shows (None until one lands).
    #[must_use]
    pub fn address(&self) -> Option<&Address> {
        self.address.as_ref()
    }

    /// The line under the address (P5-B2-F1 F2): "Requesting address…"
    /// while a call is in flight; "Requests 2.5 RTM" (+ " for `<label>`")
    /// while a VALID amount request stands; "" otherwise.
    #[must_use]
    pub fn hint(&self) -> String {
        if self.in_flight {
            return crate::i18n::tr("Requesting address…").into_owned();
        }
        let amt = self.amount.trim();
        if amt.is_empty() || !Self::amount_ok(amt) {
            return String::new();
        }
        let lab = self.label.trim();
        if lab.is_empty() {
            crate::i18n::tr_args("Requests {} RTM", &[amt])
        } else {
            crate::i18n::tr_args("Requests {} RTM for {}", &[amt, lab])
        }
    }

    /// Whether an address call is in flight.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// The amount field text (raw, as typed).
    #[must_use]
    pub fn amount_text(&self) -> &str {
        &self.amount
    }

    /// The label field text (raw, as typed).
    #[must_use]
    pub fn label_text(&self) -> &str {
        &self.label
    }

    /// The shown address's saved label ("" = unlabelled).
    #[must_use]
    pub fn address_label(&self) -> &str {
        &self.saved_label
    }

    /// "Label saved" after a write for the shown address ("" otherwise).
    #[must_use]
    pub fn label_note(&self) -> &str {
        &self.label_note
    }

    /// The label refusal line ("" = none).
    #[must_use]
    pub fn label_error(&self) -> &str {
        &self.label_error
    }

    /// The amount validation line ("" = empty or valid).
    #[must_use]
    pub fn amount_error(&self) -> &str {
        &self.amount_error
    }

    /// The "New address" brake line ("" = none).
    #[must_use]
    pub fn new_address_error(&self) -> &str {
        &self.new_address_error
    }

    /// An amount field change (P5-B2-1b decision 2): stored, validated
    /// against the send form's RTM rules; the QR follows.
    pub fn set_amount(&mut self, text: &str) {
        self.amount = text.to_owned();
        let t = text.trim();
        self.amount_error = match parse_rtm_to_sats(t) {
            Ok(0) => crate::i18n::tr("The amount must be more than zero").into_owned(),
            Ok(_) => String::new(),
            Err(e) => e,
        };
        self.rebuild_qr(None);
    }

    /// A label field change (every edit): stored and folded into the URI;
    /// the "saved" / refusal lines clear (they described the old text).
    pub fn set_label(&mut self, text: &str) {
        self.label = text.to_owned();
        self.label_note.clear();
        self.label_error.clear();
        self.rebuild_qr(None);
    }

    /// The label write a commit (Enter, leaving the field, leaving the
    /// screen, switching address) must issue — `None` when the field
    /// already holds the saved label (Fable 015). An empty field deletes
    /// the label (`Some((addr, None))`).
    #[must_use]
    pub fn pending_label_write(&self) -> Option<(Address, Option<String>)> {
        let addr = self.address.clone()?;
        let t = self.label.trim();
        if t == self.saved_label {
            return None;
        }
        Some((addr, (!t.is_empty()).then(|| t.to_owned())))
    }

    /// Apply one label write's outcome. Success: the address's saved label
    /// and its row update (and "Label saved" shows when it is the shown
    /// address). A `BadLabel` refusal for the shown address lands in the
    /// field's error line. Returns the error the app VM must toast (any
    /// other failure), else `None`.
    pub fn apply_label_write(
        &mut self,
        address: &Address,
        label: Option<String>,
        res: Result<(), CoreError>,
    ) -> Option<CoreError> {
        let shown = self.address.as_ref() == Some(address);
        match res {
            Ok(()) => {
                if shown {
                    self.saved_label = label.clone().unwrap_or_default();
                    self.label_note = crate::i18n::tr("Label saved").into_owned();
                    self.label_error.clear();
                }
                for row in self.rows.iter_mut().filter(|r| &r.address == address) {
                    row.label = label.clone();
                }
                self.rows_dirty.set(true);
                None
            }
            Err(CoreError::BadLabel(msg)) if shown => {
                self.label_error = msg;
                self.label_note.clear();
                None
            }
            Err(e) => Some(e),
        }
    }

    /// The QR payload for the current state (decision 2): the bare address
    /// string, or — while a VALID amount stands — the `raptoreum:` URI with
    /// the optional label ("" = no address).
    #[must_use]
    pub fn qr_payload(&self) -> String {
        let addr = self.address_text();
        let amt = self.amount.trim();
        if addr.is_empty() || amt.is_empty() || !Self::amount_ok(amt) {
            return addr;
        }
        let lab = self.label.trim();
        super::send::uri::build(&addr, Some(amt), (!lab.is_empty()).then_some(lab)).unwrap_or(addr)
    }

    /// The payment link (062 item 9): the URI the QR holds while an amount
    /// request stands — `None` while the QR is the bare address (the copy
    /// icon covers that case).
    #[must_use]
    pub fn payment_link(&self) -> Option<String> {
        let payload = self.qr_payload();
        (!payload.is_empty() && payload != self.address_text()).then_some(payload)
    }

    /// The form's RTM amount rule plus > 0.
    fn amount_ok(amt: &str) -> bool {
        matches!(parse_rtm_to_sats(amt), Ok(s) if s > 0)
    }

    /// Re-encode the QR symbol when its payload changed (P5-B2-1b): the
    /// command-thread buffer is reused when it already encodes the new
    /// payload; otherwise the symbol is encoded HERE. A failed encode keeps
    /// the previous symbol.
    fn rebuild_qr(&mut self, fresh: Option<(SharedPixelBuffer<Rgba8Pixel>, String)>) {
        let payload = self.qr_payload();
        if payload.is_empty() {
            self.qr = None;
            self.qr_payload.clear();
            return;
        }
        if payload == self.qr_payload {
            return;
        }
        let buf = match fresh {
            Some((b, encodes)) if encodes == payload => b,
            _ => match crate::qr::qr_to_pixels(&payload) {
                Ok(b) => b,
                Err(_) => return,
            },
        };
        self.qr = Some(buf);
        self.qr_payload = payload;
    }

    /// The current QR symbol (None until the first address encodes one).
    #[must_use]
    pub fn qr_buffer(&self) -> Option<&SharedPixelBuffer<Rgba8Pixel>> {
        self.qr.as_ref()
    }

    /// Copy the shown address through `clipboard` (pattern 25). Errors when
    /// there is no address — nothing is ever written without an explicit
    /// user action (PLAN §7 closed lane).
    pub fn copy(&self, clipboard: &mut dyn Clipboard) -> Result<(), ClipboardError> {
        let text = self.address_text();
        if text.is_empty() {
            return Err(ClipboardError::new(
                crate::i18n::tr("no address to copy").into_owned(),
            ));
        }
        clipboard.copy_text(&text)
    }

    // ── "Your addresses" (Fable 015) ─────────────────────────────────────

    /// Apply one `receive_addresses` page: `append` adds a "Show more"
    /// page; otherwise the list is replaced (entry, a new address).
    pub fn apply_list(&mut self, page: Vec<ReceiveAddress>, limit: u32, append: bool) {
        self.more = page.len() as u64 >= u64::from(limit);
        if append {
            self.rows.extend(page);
        } else {
            self.rows = page;
        }
        self.list_loaded = true;
        self.rows_dirty.set(true);
    }

    /// The `(offset, limit)` of the next "Show more" page.
    #[must_use]
    pub fn next_page(&self) -> (u32, u32) {
        (
            u32::try_from(self.rows.len()).unwrap_or(u32::MAX),
            LIST_PAGE,
        )
    }

    /// The `limit` of a full reload from the top (at least one page, at
    /// least what is loaded — a reload keeps the user's paging).
    #[must_use]
    pub fn reload_limit(&self) -> u32 {
        u32::try_from(self.rows.len())
            .unwrap_or(u32::MAX)
            .max(LIST_PAGE)
    }

    /// Whether another page may exist ("Show more").
    #[must_use]
    pub fn more(&self) -> bool {
        self.more
    }

    /// The loaded rows' count.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Row `index`'s full address (what its copy icon copies).
    #[must_use]
    pub fn row_address(&self, index: usize) -> Option<String> {
        self.rows
            .get(index)
            .map(|r| r.address.display(params_for(self.network)))
    }

    /// The line where the list would be ("" while rows show).
    #[must_use]
    pub fn list_note(&self) -> std::borrow::Cow<'static, str> {
        if !self.rows.is_empty() {
            "".into()
        } else if self.list_loaded {
            crate::i18n::tr("No addresses yet")
        } else {
            crate::i18n::tr("Loading addresses…")
        }
    }

    /// The rows as the screen shows them.
    #[must_use]
    pub fn row_views(&self) -> Vec<RowView> {
        let params = params_for(self.network);
        self.rows
            .iter()
            .map(|r| {
                let full = r.address.display(params);
                let status = if !r.used {
                    crate::i18n::tr("Unused").into_owned()
                } else if r.payments == 0 {
                    crate::i18n::tr("Used").into_owned()
                } else if r.payments == 1 {
                    crate::i18n::tr("Used · 1 payment").into_owned()
                } else {
                    crate::i18n::tr_args("Used · {} payments", &[&r.payments.to_string()])
                };
                let meta = if r.received_sats > 0 {
                    // P6-X37: the address total is a browsed amount.
                    crate::i18n::tr_args(
                        "Received {}",
                        &[&super::format::browse_amount(r.received_sats)],
                    )
                } else {
                    String::new()
                };
                let label = r.label.clone().unwrap_or_default();
                RowView {
                    title: if label.is_empty() {
                        crate::i18n::tr("No label").into_owned()
                    } else {
                        label.clone()
                    },
                    labelled: !label.is_empty(),
                    address: elide_middle(&full),
                    current: self.address.as_ref() == Some(&r.address),
                    address_full: full,
                    status,
                    meta,
                }
            })
            .collect()
    }
}

/// An address elided in the middle for a list row (Fable 015): the first and
/// last eight characters around an ellipsis; a short string stays whole.
fn elide_middle(s: &str) -> String {
    let n = s.chars().count();
    if n <= 20 {
        return s.to_owned();
    }
    let head: String = s.chars().take(8).collect();
    let tail: String = s.chars().skip(n - 8).collect();
    format!("{head}…{tail}")
}

/// Write the `Receive` global from the view model: the address line, the QR
/// symbol (the Slint `Image` is built HERE on the UI thread — 1.18.1's
/// `Image` is !Send), the fields and their lines, the hint, the brake line,
/// the busy flag and — only when they changed — the list rows.
pub fn sync_to_global(app: &App, vm: &ReceiveVm) {
    let g = app.global::<ReceiveGlobal>();
    g.set_address_text(vm.address_text().into());
    g.set_qr(match vm.qr.as_ref() {
        Some(buf) => slint::Image::from_rgba8(buf.clone()),
        None => slint::Image::default(),
    });
    g.set_amount_value(vm.amount_text().into());
    g.set_amount_error(crate::i18n::tr_dyn(vm.amount_error()).into());
    g.set_label_value(vm.label_text().into());
    g.set_label_error(crate::i18n::tr_dyn(vm.label_error()).into());
    g.set_label_note(vm.label_note().into());
    g.set_hint(vm.hint().into());
    g.set_link_active(vm.payment_link().is_some());
    g.set_new_address_error(vm.new_address_error().into());
    g.set_panel(vm.panel.as_str().into());
    g.set_panel_words(matches!(
        vm.panel,
        NewAddressPanel::ImportedKeyWarning { words: true }
    ));
    g.set_busy(vm.in_flight);
    g.set_more(vm.more());
    g.set_list_note(vm.list_note().as_ref().into());
    if vm.rows_dirty.replace(false) {
        let items: Vec<ReceiveRow> = vm
            .row_views()
            .into_iter()
            .enumerate()
            .map(|(i, r)| ReceiveRow {
                index: i32::try_from(i).unwrap_or(i32::MAX),
                title: SharedString::from(r.title),
                labelled: r.labelled,
                address: SharedString::from(r.address),
                address_full: SharedString::from(r.address_full),
                status: SharedString::from(r.status),
                meta: SharedString::from(r.meta),
                current: r.current,
            })
            .collect();
        g.set_rows(ModelRc::new(VecModel::from(items)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Params;

    /// A fake clipboard (pattern 25): records what it was asked to copy.
    #[derive(Default)]
    struct FakeClipboard {
        copied: Vec<String>,
    }

    impl Clipboard for FakeClipboard {
        fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            self.copied.push(text.to_string());
            Ok(())
        }
    }

    /// A mainnet vector address (test-vectors/addresses/mainnet.json,
    /// node-captured — base58 only, ADR-0004; the wallet emits no bech32):
    /// the P2PKH entry for odd tags, the P2SH entry for even ones.
    fn sample_address(tag: u8) -> Address {
        let s = if tag.is_multiple_of(2) {
            "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx" // p2sh
        } else {
            "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh" // p2pkh
        };
        Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
    }

    fn data(tag: u8, label: Option<&str>) -> ReceiveData {
        let address = sample_address(tag);
        let qr = crate::qr::qr_to_pixels(&address.display(params_for(Chain::Mainnet)))
            .expect("qr encodes");
        ReceiveData {
            address,
            qr,
            label: label.map(str::to_owned),
        }
    }

    fn row(tag: u8, label: Option<&str>, used: bool, payments: u32, sats: u64) -> ReceiveAddress {
        ReceiveAddress {
            address: sample_address(tag),
            index: u32::from(tag),
            label: label.map(str::to_owned),
            used,
            payments,
            received_sats: sats,
            last_used: None,
        }
    }

    #[test]
    fn the_dormant_bech32_arm_round_trips_through_display_and_parse() {
        // ADR-0004: the bech32 arm stays for API completeness: ONE
        // round-trip pins its codec.
        let addr = Address::Bech32 {
            hrp: "rtm".to_string(),
            program: vec![0u8; 20],
        };
        let text = addr.display(&Params::MAINNET);
        assert!(text.starts_with("rtm1"), "BIP-173 v0 display form: {text}");
        let back = Address::parse(&text, &Params::MAINNET).expect("bech32 parses");
        assert_eq!(back, addr, "the arm survives a display → parse round-trip");
        assert_eq!(back.display(&Params::MAINNET), text, "and the string does");
    }

    #[test]
    fn copy_writes_the_plain_address_to_the_clipboard() {
        let mut vm = ReceiveVm::new();
        vm.apply_receive(Ok(data(1, None)));
        // 038: the shown line IS the plain string (no grouping) and the copy
        // icon copies exactly it — even while an amount request stands.
        vm.set_amount("2.5");
        let mut fake = FakeClipboard::default();
        vm.copy(&mut fake).expect("copy succeeds");
        assert_eq!(fake.copied, vec!["RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh"]);
        assert_eq!(vm.address_text(), "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh");
    }

    #[test]
    fn copy_without_an_address_errors_and_writes_nothing() {
        let vm = ReceiveVm::new();
        let mut fake = FakeClipboard::default();
        assert!(vm.copy(&mut fake).is_err(), "no address → typed error");
        assert!(fake.copied.is_empty(), "nothing reached the clipboard");
    }

    /// 062 item 9: the payment link is exactly what the QR holds, and only
    /// while an amount request stands.
    #[test]
    fn the_payment_link_is_the_qr_uri_only_while_an_amount_stands() {
        let mut vm = ReceiveVm::new();
        assert_eq!(vm.payment_link(), None, "no address: no link");
        vm.apply_receive(Ok(data(1, None)));
        assert_eq!(vm.payment_link(), None, "bare address: the icon covers it");
        vm.set_label("Bob");
        assert_eq!(vm.payment_link(), None, "a label alone never makes a URI");
        vm.set_amount("2.5");
        let link = vm.payment_link().expect("a request stands");
        assert_eq!(link, vm.qr_payload(), "the link IS the QR payload");
        assert!(link.starts_with("raptoreum:"), "{link}");
        vm.set_amount("1.2.3");
        assert_eq!(vm.payment_link(), None, "an invalid amount: no link");
    }

    /// Fable 015: the label field is the shown address's label; a commit
    /// writes only a change, success updates the saved label, the row and
    /// the "Label saved" line.
    #[test]
    fn a_label_commit_writes_only_a_change_and_success_updates_the_row() {
        let mut vm = ReceiveVm::new();
        vm.apply_receive(Ok(data(1, Some("Rent"))));
        vm.apply_list(vec![row(1, Some("Rent"), false, 0, 0)], LIST_PAGE, false);
        assert_eq!(vm.label_text(), "Rent", "the field holds the saved label");
        assert_eq!(vm.pending_label_write(), None, "nothing changed");

        vm.set_label("  Rent from Bob ");
        let (addr, label) = vm.pending_label_write().expect("a change");
        assert_eq!(addr, sample_address(1));
        assert_eq!(label.as_deref(), Some("Rent from Bob"), "trimmed");

        assert!(vm.apply_label_write(&addr, label, Ok(())).is_none());
        assert_eq!(vm.address_label(), "Rent from Bob");
        assert_eq!(vm.label_note(), "Label saved");
        assert_eq!(vm.row_views()[0].title, "Rent from Bob", "the row updates");
        assert_eq!(vm.pending_label_write(), None, "saved: nothing pending");

        // Clearing the field deletes the label.
        vm.set_label("");
        assert_eq!(vm.label_note(), "", "an edit clears the saved line");
        assert_eq!(vm.pending_label_write(), Some((sample_address(1), None)));
        vm.apply_label_write(&sample_address(1), None, Ok(()));
        let v = &vm.row_views()[0];
        assert_eq!((v.title.as_str(), v.labelled), ("No label", false));
    }

    #[test]
    fn a_bad_label_shows_in_the_field_and_other_errors_go_to_the_toast() {
        let mut vm = ReceiveVm::new();
        vm.apply_receive(Ok(data(1, None)));
        vm.set_label("x");
        let addr = sample_address(1);
        let shown = vm.apply_label_write(
            &addr,
            Some("x".into()),
            Err(CoreError::BadLabel("too long".into())),
        );
        assert!(shown.is_none(), "the field explains it");
        assert_eq!(vm.label_error(), "too long");
        assert_eq!(vm.address_label(), "", "nothing saved");
        let other = vm.apply_label_write(&addr, Some("x".into()), Err(CoreError::NotStarted));
        assert!(matches!(other, Some(CoreError::NotStarted)), "toast it");
    }

    /// Fable 015: rows format status, received total, the middle-elided
    /// address and the shown flag; a row press shows that address.
    #[test]
    fn rows_format_and_a_row_press_shows_that_address() {
        let mut vm = ReceiveVm::new();
        vm.apply_receive(Ok(data(1, None)));
        vm.apply_list(
            vec![
                row(0, None, false, 0, 0),
                row(1, Some("Shop"), true, 3, 750_000_000),
            ],
            LIST_PAGE,
            false,
        );
        let v = vm.row_views();
        assert_eq!(v[0].status, "Unused");
        assert_eq!(v[0].meta, "");
        assert_eq!(v[0].title, "No label");
        assert!(!v[0].current);
        assert_eq!(v[0].address, "7eFgZY4h…G78HCLhx", "elided in the middle");
        assert_eq!(v[0].address_full, "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx");
        assert_eq!(v[1].status, "Used · 3 payments");
        assert_eq!(v[1].meta, "Received 7.50 RTM", "P6-X37: 2 decimals");
        assert!(v[1].current, "part 1 shows this one");

        let before = vm.qr_payload();
        assert!(vm.select_row(0));
        assert_eq!(vm.address_text(), "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx");
        assert_ne!(vm.qr_payload(), before, "the QR swapped");
        assert!(vm.row_views()[0].current);
        assert_eq!(
            vm.row_address(1).as_deref(),
            Some("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh")
        );
        assert!(!vm.select_row(9), "a stale index is ignored");
    }

    #[test]
    fn paging_tracks_more_and_appends() {
        let mut vm = ReceiveVm::new();
        assert_eq!(vm.list_note(), "Loading addresses…");
        vm.apply_list(vec![row(1, None, false, 0, 0)], 1, false);
        assert!(vm.more(), "a full page: another may exist");
        assert_eq!(vm.next_page(), (1, LIST_PAGE));
        vm.apply_list(vec![], LIST_PAGE, true);
        assert!(!vm.more());
        assert_eq!(vm.row_count(), 1);
        assert_eq!(vm.reload_limit(), LIST_PAGE);
        vm.apply_list(vec![], LIST_PAGE, false);
        assert_eq!(vm.list_note(), "No addresses yet");
    }

    #[test]
    fn the_own_label_lands_with_the_address_and_clears_on_the_next() {
        // P6-BOOK-2: the address's own label (the book's OWN half —
        // Core::own_labels) lands with the result and shows under the
        // address; a next result without one clears the line.
        let mut vm = ReceiveVm::new();
        assert_eq!(vm.address_label(), "");
        assert_eq!(vm.label_text(), "", "no address yet: an empty field");

        let addr = sample_address(1);
        vm.apply_receive(Ok(ReceiveData {
            address: addr.clone(),
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Mainnet)))
                .expect("qr encodes"),
            label: Some("Rent".into()),
        }));
        assert_eq!(vm.address_label(), "Rent");
        assert_eq!(
            vm.label_text(),
            "Rent",
            "the field holds the saved label (Fable 015)"
        );

        // The next address is unlabelled: the line clears.
        let second = sample_address(3);
        let second_text = second.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: second,
            qr: crate::qr::qr_to_pixels(&second_text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.address_label(), "");
        assert_eq!(vm.label_text(), "", "the field follows the shown address");
    }

    #[test]
    fn hint_tracks_the_in_flight_flag_and_apply_keeps_state_on_error() {
        let mut vm = ReceiveVm::new();
        assert!(!vm.in_flight());
        assert_eq!(vm.hint(), "");

        vm.begin_fetch();
        assert!(vm.in_flight());
        assert_eq!(vm.hint(), "Requesting address…");

        // An error keeps the previous state (none yet) and clears the flag.
        vm.apply_receive(Err(CoreError::NotStarted));
        assert!(!vm.in_flight());
        assert_eq!(vm.address_text(), "");

        // A success lands both halves; a LATER error keeps them.
        let addr = sample_address(7);
        vm.apply_receive(Ok(ReceiveData {
            address: addr.clone(),
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Mainnet)))
                .expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.address_text(), addr.display(params_for(Chain::Mainnet)));
        assert!(vm.qr_buffer().is_some());
        vm.apply_receive(Err(CoreError::NotStarted));
        assert_eq!(vm.address_text(), addr.display(params_for(Chain::Mainnet)));
        assert!(
            vm.qr_buffer().is_some(),
            "the old symbol survives a failed fetch"
        );
    }

    #[test]
    fn a_valid_amount_hints_what_the_qr_holds() {
        // P5-B2-F1 F2: while an amount request stands, the line under the
        // address says what the QR encodes (the copy stays on the address).
        let mut vm = ReceiveVm::new();
        let addr = sample_address(1);
        vm.apply_receive(Ok(ReceiveData {
            address: addr,
            qr: crate::qr::qr_to_pixels("a placeholder payload").expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.hint(), "", "no request yet");

        vm.set_amount("2.5");
        assert_eq!(vm.hint(), "Requests 2.5 RTM", "the line names the request");

        vm.set_label("Coffee");
        assert_eq!(
            vm.hint(),
            "Requests 2.5 RTM for Coffee",
            "the label joins the note"
        );

        // An invalid amount never claims a request (the error line says why
        // the QR stays on the bare address).
        vm.set_amount("1.2.3");
        assert_eq!(vm.hint(), "");

        vm.set_amount("2.5");
        vm.set_label("");
        assert_eq!(vm.hint(), "Requests 2.5 RTM");

        // Clearing the amount ends the request.
        vm.set_amount("");
        assert_eq!(vm.hint(), "");

        // An in-flight fetch takes over the line.
        vm.begin_fetch();
        assert_eq!(vm.hint(), "Requesting address…");
    }

    #[test]
    fn an_amount_switches_the_qr_payload_to_the_uri_and_clearing_restores() {
        let mut vm = ReceiveVm::new();
        let addr = sample_address(3);
        let text = addr.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: addr,
            qr: crate::qr::qr_to_pixels(&text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.qr_payload(), text, "no amount: the bare address");

        // An amount request: the payload becomes the raptoreum: URI (the
        // P5-B2-1b decision 2 — built by src/vm/send::uri).
        vm.set_amount("2.5");
        assert_eq!(vm.amount_error(), "", "2.5 is a valid RTM decimal");
        assert_eq!(
            vm.qr_payload(),
            crate::vm::send::uri::build(&text, Some("2.5"), None).expect("uri builds")
        );

        // The optional label joins the URI (build percent-encodes it).
        vm.set_label("Acme <Co>");
        assert_eq!(
            vm.qr_payload(),
            crate::vm::send::uri::build(&text, Some("2.5"), Some("Acme <Co>")).expect("uri builds")
        );

        // Clearing the amount restores the bare address (the label stays in
        // the field, but a URI needs an amount).
        vm.set_amount("");
        assert_eq!(vm.qr_payload(), text, "no amount: back to the address");

        // A label alone never makes a URI.
        vm.set_label("");
        assert_eq!(vm.qr_payload(), text);
    }

    #[test]
    fn an_invalid_amount_keeps_the_qr_on_the_address_and_sets_the_error_line() {
        let mut vm = ReceiveVm::new();
        let addr = sample_address(4);
        let text = addr.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: addr,
            qr: crate::qr::qr_to_pixels(&text).expect("qr encodes"),
            label: None,
        }));

        for bad in ["abc", "1.2.3", "0", "1.000000001"] {
            vm.set_amount(bad);
            assert!(
                !vm.amount_error().is_empty(),
                "{bad} is rejected: {}",
                vm.amount_error()
            );
            assert_eq!(
                vm.qr_payload(),
                text,
                "{bad}: the QR never encodes a malformed URI"
            );
        }

        // Back to a valid amount clears the error and restores the URI.
        vm.set_amount("1");
        assert_eq!(vm.amount_error(), "");
        assert_eq!(
            vm.qr_payload(),
            crate::vm::send::uri::build(&text, Some("1"), None).expect("uri builds")
        );
    }

    #[test]
    fn a_new_address_keeps_the_amount_request() {
        let mut vm = ReceiveVm::new();
        let first = sample_address(5);
        let first_text = first.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: first,
            qr: crate::qr::qr_to_pixels(&first_text).expect("qr encodes"),
            label: None,
        }));
        vm.set_amount("5");
        assert_eq!(
            vm.qr_payload(),
            crate::vm::send::uri::build(&first_text, Some("5"), None).expect("uri builds")
        );

        // The next address lands with the request still standing: the URI
        // moves to the new address (a fresh encode replaces the symbol).
        let second = sample_address(6);
        let second_text = second.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: second,
            qr: crate::qr::qr_to_pixels(&second_text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.address_text(), second_text);
        assert_eq!(
            vm.qr_payload(),
            crate::vm::send::uri::build(&second_text, Some("5"), None).expect("uri builds")
        );
        assert!(vm.qr_buffer().is_some(), "the symbol re-encoded");
    }

    #[test]
    fn without_an_address_the_payload_is_empty_and_the_qr_never_encodes() {
        let vm = ReceiveVm::new();
        assert_eq!(vm.qr_payload(), "");
        assert!(vm.qr_buffer().is_none());
        // Typing before an address lands: still no payload (no URI can be
        // built for an address that does not exist).
        let mut vm = vm;
        vm.set_amount("3");
        assert_eq!(vm.qr_payload(), "");
        assert!(vm.qr_buffer().is_none());
        vm.set_label("x");
        assert_eq!(vm.qr_payload(), "");
        assert!(vm.qr_buffer().is_none());
    }

    #[test]
    fn the_too_many_unused_brake_shows_the_limit_line() {
        let mut vm = ReceiveVm::new();
        let first = sample_address(5);
        let first_text = first.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: first,
            qr: crate::qr::qr_to_pixels(&first_text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.new_address_error(), "");

        // "New address" hits the 20-unused brake (P5-FX-018, the owner's D7):
        // the screen shows its error line instead of a toast (the app VM
        // skips the toast when this returns true), and the previous address
        // survives.
        vm.begin_fetch();
        assert!(vm.in_flight(), "the request is in flight");
        assert!(
            vm.apply_receive(Err(CoreError::TooManyUnused { count: 20 })),
            "the refusal is surfaced by the screen's line, not a toast"
        );
        assert_eq!(
            vm.new_address_error(),
            "You already have 20 unused addresses: share one of those, or wait for a payment."
        );
        assert!(!vm.in_flight(), "the busy flag clears");
        assert_eq!(
            vm.address_text(),
            first_text,
            "the previous address survives"
        );

        // A retry supersedes the stale line…
        vm.begin_fetch();
        assert_eq!(
            vm.new_address_error(),
            "",
            "a fresh request clears the line"
        );
        // …and a landing address clears it too.
        let second = sample_address(6);
        let second_text = second.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: second,
            qr: crate::qr::qr_to_pixels(&second_text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.new_address_error(), "");
        assert_eq!(vm.address_text(), second_text);
    }

    /// P6-X74: which panel a "New address" press shows, by wallet kind.
    #[test]
    fn the_new_address_panel_follows_the_wallets_keys() {
        let src = |hd_chain, imported_keys, words, imported_warning_seen| AddressSource {
            hd_chain,
            imported_keys,
            words,
            imported_warning_seen,
        };
        // Imported keys only (a WIF import): no new addresses, ever.
        assert_eq!(
            NewAddressPanel::for_source(&src(false, true, false, false)),
            NewAddressPanel::NoNewAddresses
        );
        assert_eq!(
            NewAddressPanel::for_source(&src(false, true, false, true)),
            NewAddressPanel::NoNewAddresses,
            "an acknowledgement never turns a WIF wallet into a chain"
        );
        // A chain beside imported keys: the warning until acknowledged.
        assert_eq!(
            NewAddressPanel::for_source(&src(true, true, true, false)),
            NewAddressPanel::ImportedKeyWarning { words: true }
        );
        assert_eq!(
            NewAddressPanel::for_source(&src(true, true, false, false)),
            NewAddressPanel::ImportedKeyWarning { words: false }
        );
        assert_eq!(
            NewAddressPanel::for_source(&src(true, true, true, true)),
            NewAddressPanel::None
        );
        // A plain wallet (created, words or xpub restore): no panel.
        assert_eq!(
            NewAddressPanel::for_source(&src(true, false, true, false)),
            NewAddressPanel::None
        );

        // The panel ends the call; a fresh request closes it.
        let mut vm = ReceiveVm::new();
        vm.begin_fetch();
        vm.show_panel(NewAddressPanel::NoNewAddresses);
        assert!(!vm.in_flight(), "the panel ends the call");
        assert_eq!(vm.panel().as_str(), "none");
        vm.begin_fetch();
        assert_eq!(
            vm.panel(),
            NewAddressPanel::None,
            "a fresh request closes it"
        );
    }
}
