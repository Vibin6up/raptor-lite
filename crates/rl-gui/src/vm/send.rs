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
//!   **Send all** sends `SendAmount::Max`: Core sizes it, the GUI never
//!   does coin or fee math. While it is on, the amount box is read-only
//!   and shows what the recipient gets after the fee — from a preview
//!   `draft_send` (nothing broadcast; P6-M4a, FINDINGS M4/M11).
//! - **Fee** — presets from `rl_core::FEE_PRESETS_SAT_PER_VB` (Minimum 1,
//!   Priority 2 sat/vB; P6-V06, finding 004, the owner, 11-22); **Minimum
//!   sends `None`** so the wallet default applies; custom is the range
//!   `rl_core::api::FEE_RATE_MIN_SAT_PER_VB..=FEE_RATE_MAX_SAT_PER_VB`
//!   (1..=1000 sat/vB, decision 3). A send the network refused for its
//!   fee offers ONE button, "Send again at Priority (2 sat/vB)": a Core
//!   re-draft over the refused transaction's exact inputs, opened for
//!   review ([`request_priority_redraft`], [`start_priority_review`]).
//! - **Next** — enabled only with a valid address AND a valid amount
//!   (decision 4); `SendVm::build_request` produces the frozen
//!   `SendRequest` P5-A3-2's sheet confirms via `Core::draft_send`.
//! - **Address book** (P6-M10, FINDINGS M10) — the picker beside the
//!   address box lists the saved contacts (search once the book is longer
//!   than the picker's screen); a pick fills address and label. A typed or
//!   pasted address that is in the book fills an EMPTY Label box with its
//!   name — never a typed label. The book is read through the door
//!   (`ReviewDoor::address_book`) each time the screen is shown.
//!
//! The balance and the price are pushed in by the caller
//! (`set_spendable` / `apply_price` — P5-A3-2 wires the `Core` calls);
//! this VM holds no handles, so every rule is unit-testable node-less.

use crate::App;
use crate::SendForm; // app.slint re-exports it (one line, scope grant 11-10)
use crate::SendReview; // app.slint re-exports it (one line, P5-A3-2 scope grant)
use crate::core_handle::CoreHandle;
use crate::vm::asset_create::{AssetCreateResult, CreateOutcome, create_error_message};
use crate::vm::asset_mint::{IssueKind, IssueSheet, mint_error_message};
use crate::vm::format::TimeZone;
use crate::vm::messages::{self, AmountProblem};
use crate::vm::spend_window::SheetAuth;
use rl_core::api::{
    AssetMintDraft, AssetSendRequest, CoreError, Draft, DraftId, FiatPrice, FutureParams,
    LockStatus, LongLockOverride, SecretString, SendAmount, SendRequest, SpendProof,
};
use rl_core::{Address, Chain, Params, Txid};
use slint::ComponentHandle;
use slint::SharedString;
use slint::{Model, ModelRc, VecModel};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

/// `raptoreum:` URI parse and build (the card owns `src/vm/uri.rs`; it is
/// attached here as a child module via `#[path]` so `vm/mod.rs` — owned by
/// the shell card — stays untouched).
#[path = "uri.rs"]
pub mod uri;

/// The fee preset the form shows (decision 3; P6-V06, finding 004,
/// The owner, 11-22: Minimum is the default, Priority is double it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FeePreset {
    /// 1 sat/vB (`FEE_PRESETS_SAT_PER_VB[0]`); sends `None` — the wallet
    /// default fee applies.
    #[default]
    Minimum,
    /// 2 sat/vB (`FEE_PRESETS_SAT_PER_VB[1]`).
    Priority,
    /// A user-typed rate in
    /// `FEE_RATE_MIN_SAT_PER_VB..=FEE_RATE_MAX_SAT_PER_VB` (1..=1000 sat/vB).
    Custom,
}

impl FeePreset {
    /// The preset's sat/vB rate (`Custom` carries its own, validated in the VM).
    #[must_use]
    pub const fn rate(self) -> Option<u32> {
        match self {
            FeePreset::Minimum => Some(rl_core::api::FEE_PRESETS_SAT_PER_VB[0]),
            FeePreset::Priority => Some(rl_core::api::FEE_PRESETS_SAT_PER_VB[1]),
            FeePreset::Custom => None,
        }
    }

    /// The preset's display name for the caption line (P6-UI2a).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            FeePreset::Minimum => "Minimum",
            FeePreset::Priority => "Priority",
            FeePreset::Custom => "Custom",
        }
    }

    /// The line shown under the preset row (P6-UI2a): the rate named, e.g.
    /// `"Minimum · 1 sat/vB (wallet default)"` — the preset's name, its
    /// sat/vB rate, and the "(wallet default)" tag for Minimum (it sends
    /// `None`, so the wallet's default fee is what actually applies).
    #[must_use]
    pub fn rate_text(self, custom_rate: u32) -> String {
        let rate = self.rate().unwrap_or(custom_rate).to_string();
        match self {
            FeePreset::Minimum => {
                crate::i18n::tr_args("Minimum · {} sat/vB (wallet default)", &[&rate])
            }
            p => crate::i18n::tr_args(
                "{} · {} sat/vB",
                &[crate::i18n::tr(p.name()).as_ref(), &rate],
            ),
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
    /// P6-M4c (FINDINGS M4, the owner, 11-21): Fee included — the typed amount
    /// is the TOTAL that leaves the wallet and Core takes the fee out of
    /// the recipient's share (`SendAmount::FeeIncluded`, P6-M4b), so the
    /// ledger shows a round number. Off for every new send. This is the
    /// user's OWN choice for a typed amount: while Send all is on the
    /// switch shows on and locked (P6-V05, Fable 003 —
    /// [`SendVm::fee_included_shown`]) and this value is kept for when
    /// Send all goes off again.
    fee_included: bool,
    /// The box must show the typed amount again (Send all went off —
    /// P6-V05, Fable 005) and [`sync`] must push it into the field once.
    push_amount: bool,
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
    /// P6-X153: the wallet's first scan runs ([`Self::set_first_scan`]).
    first_scan: bool,
    /// P6-X31-R (C2): a send whose sheet was left while its Confirm ran is
    /// still out (the app VM's `left_while_sending`, mirrored here for the
    /// draft paths in this file). Only that send's own result frees the
    /// form ([`Self::end_draft`]); a late draft does not
    /// ([`Self::end_late_draft`]).
    left_send_out: bool,
    /// P6-X31-R (C6): counts the sends this form started
    /// ([`Self::begin_draft`]). A Priority re-draft asked before a later
    /// send lands stale ([`Self::land_priority_redraft_at`]).
    send_epoch: u64,
    /// The fields' text diverged from the VM's values and [`sync`] must
    /// push them into the fields once: a pasted `raptoreum:` URI (the
    /// field still holds the URI the user pasted) or a picked contact
    /// ([`SendVm::apply_picked`] — the field still holds the previous
    /// address text).
    uri_filled: bool,
    /// P6-V01: the address text a pick hands the box (the contact's display
    /// address, even when it fails this chain's check — the box shows it
    /// next to its error line, like a typed one, instead of going blank).
    picked_text: Option<String>,
    /// The last landed Send-all preview (P6-M4a, FINDINGS M4/M11): the
    /// fee the sweep pays and what the recipient gets, stamped with the
    /// inputs it was built for.
    sweep: Option<SweepPreview>,
    /// A Send-all preview `draft_send` is in flight (nothing is ever
    /// broadcast — a draft, expiring on its own).
    sweep_in_flight: bool,
    /// The inputs the IN-FLIGHT preview was built for (stale-landing
    /// guard: a result that lands after its inputs moved is wrong for
    /// the current form and is dropped).
    in_flight_inputs: Option<SweepInputs>,
    /// The last validation found the amount above the spendable balance
    /// (the over-balance error kind — the "Send all instead" offer
    /// condition, distinct from the other amount errors).
    amount_exceeds_balance: bool,
    /// P6-M10 (FINDINGS M10): the address book (address → name, book
    /// order — the address book screen's order), pushed in when the Send
    /// screen is shown ([`SendVm::apply_book`]; `[]` until it lands).
    book: Vec<(Address, String)>,
    /// The label box holds the book's name for the address (filled by the
    /// known-address rule or a pick), not text the user typed: the next
    /// address change may replace or clear it. A typed label is never
    /// touched.
    label_from_book: bool,
    /// The VM changed the label (the known-address rule) and [`sync`]
    /// must push it into the field once.
    push_label: bool,
    /// The address-book picker is open.
    book_open: bool,
    /// The picker's search text.
    book_query: String,
    /// The highlighted picker row (an index into [`SendVm::book_rows`]).
    book_sel: usize,
    /// The picker's rows changed and [`sync`] must push them once.
    push_book: bool,
    /// P6-V06 (finding 004): Core's Priority re-draft of the send the
    /// network just refused for its fee — the "Send again at Priority"
    /// button shows while it is set; single use.
    priority_offer: Option<PriorityOffer>,
    /// P6-V26 (finding 026 part b): Core refused this form's send as too
    /// many small coins for one transaction (`TxTooLarge`); stamped with
    /// the inputs it was refused for, so the "Open Input Consolidation"
    /// offer goes away as soon as the form changes.
    too_many_coins: Option<(SweepInputs, bool, String)>,
    /// P6-X76a (the owner's rc.1 notes): the form sends a future — the
    /// Futures page's "Send a future" opened it (the app VM sets this on
    /// every entry to Send). Send all and Fee included stay off (Core
    /// builds no future with the fee taken out of the amount, and the
    /// sheet hides "Make this a Future" then), and the review sheet opens
    /// with "Make this a Future" on ([`apply_plain_draft`]).
    future_mode: bool,
}

/// P6-V06 (finding 004, the owner, 11-22): a landed Priority re-draft — the
/// draft Core built over the refused transaction's exact inputs, and the
/// request (the refused send's, at the Priority rate) the review keeps.
#[derive(Clone, Debug)]
struct PriorityOffer {
    draft: Draft,
    request: SendRequest,
}

/// P6-M10: the picker shows this many rows at once; a longer book gets the
/// search box (the list then scrolls).
pub const BOOK_ROWS_PER_SCREEN: usize = 4;

/// The inputs a Send-all preview depends on: the destination (the
/// request must build), the fee rate (the fee size) and the balance (the
/// coins Core sweeps). A preview is FRESH only while these still match —
/// anything else sends the box back to "…" until a new one lands.
#[derive(Clone, Debug, PartialEq)]
struct SweepInputs {
    address: String,
    preset_index: i32,
    custom_rate: u32,
    spendable: Option<u64>,
}

/// A landed Send-all preview (FINDINGS M4/M11): the fee the sweep pays
/// and the amount the recipient gets after it. Both come from a real
/// `Core::draft_send` with `SendAmount::Max` (Core sizes the sweep — the
/// GUI does no coin or fee math); nothing is broadcast.
#[derive(Clone, Debug)]
struct SweepPreview {
    /// The inputs the preview was built from (freshness stamp).
    inputs: SweepInputs,
    /// The draft's miner fee (+ special fee) in sats.
    fee_sats: u64,
    /// The draft's payment output in sats (what the recipient gets).
    amount_sats: u64,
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
            fee_included: false,
            push_amount: false,
            preset: FeePreset::default(),
            custom_rate: 1,
            custom_error: String::new(),
            label: String::new(),
            spendable: None,
            in_flight: false,
            first_scan: false,
            left_send_out: false,
            send_epoch: 0,
            uri_filled: false,
            picked_text: None,
            sweep: None,
            sweep_in_flight: false,
            in_flight_inputs: None,
            amount_exceeds_balance: false,
            book: Vec::new(),
            label_from_book: false,
            push_label: false,
            book_open: false,
            book_query: String::new(),
            book_sel: 0,
            push_book: true,
            priority_offer: None,
            too_many_coins: None,
            future_mode: false,
        }
    }

    /// P6-X76a: open the form as a future send (`true`, the Futures page's
    /// "Send a future") or as the plain form (`false`, every other entry).
    /// A future send turns Send all and Fee included off.
    pub fn set_future_mode(&mut self, on: bool) {
        self.future_mode = on;
        if on {
            if self.max {
                self.set_max(false);
            }
            self.fee_included = false;
            self.revalidate_amount();
        }
    }

    /// P6-X76a: the form sends a future ([`Self::set_future_mode`]).
    #[must_use]
    pub fn future_mode(&self) -> bool {
        self.future_mode
    }

    /// P6-V26 (finding 026 part b): Core refused the form's send (Send all
    /// or a typed amount) because it needs too many small coins for one
    /// transaction. The form offers "Open Input Consolidation" until any of
    /// its inputs change.
    pub fn set_too_many_coins(&mut self) {
        self.too_many_coins = Some((self.sweep_inputs(), self.max, self.amount.clone()));
    }

    /// The form shows the too-many-coins refusal and its "Open Input
    /// Consolidation" button: the refusal still matches the form.
    #[must_use]
    pub fn offer_consolidation(&self) -> bool {
        self.too_many_coins
            .as_ref()
            .is_some_and(|(inputs, max, amount)| {
                *inputs == self.sweep_inputs() && *max == self.max && *amount == self.amount
            })
    }

    // ------------------------------------------------------------------
    // address (decision 1)

    /// Set the address field. A `raptoreum:` URI fills address, amount and
    /// label; anything else is parsed as a plain address. Returns the error
    /// line ("" = accepted).
    ///
    /// P6-G17 (finding 055(1)): the scheme is matched case-insensitively —
    /// `uri::parse` accepts any case, and a QR's `RAPTOREUM:` link must not
    /// be treated as a 10-character address.
    ///
    /// P6-M10 (FINDINGS M10): an address that is in the book shows its
    /// name in the Label box (the known-address rule: an empty or
    /// book-filled box only, never a typed label), unless a pasted URI
    /// named a label.
    pub fn set_address(&mut self, text: &str) -> &str {
        let text = text.trim();
        let mut uri_label = false;
        if text
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("raptoreum:"))
        {
            uri_label = self.apply_uri(text);
        } else if text.is_empty() {
            self.address.clear();
            self.address_error.clear();
        } else if let Some(m) = messages::address_error(text, &self.params) {
            self.address = String::new();
            self.address_error = m.to_owned();
        } else {
            self.address = text.to_owned();
            self.address_error.clear();
        }
        if !uri_label {
            self.apply_known_label();
        }
        &self.address_error
    }

    /// Apply a pasted `raptoreum:` URI (decision 1): the URI's address is
    /// validated, its `amount` fills the amount field (switching to RTM
    /// mode — a URI's amount is RTM) and its `label` fills the label. A URI
    /// that carries an amount turns Max OFF (P5-FX-009: the payer asked for
    /// a specific amount — the request must send it, not a sweep).
    /// Returns true when the URI named a label (P6-M10: the book's name
    /// then stays out of it).
    fn apply_uri(&mut self, uri_text: &str) -> bool {
        let mut named = false;
        match uri::parse(uri_text, &self.params) {
            Ok(p) => {
                self.address = p.address.clone();
                self.address_error.clear();
                if let Some(a) = p.amount {
                    self.mode = AmountMode::Rtm;
                    self.amount = a;
                    self.max = false;
                    // P6-X07 (finding 106): the link names what the payee
                    // gets — a Fee included left on must not take the fee
                    // out of it.
                    self.fee_included = false;
                    self.revalidate_amount();
                }
                if let Some(l) = p.label {
                    self.label = l;
                    self.label_from_book = false;
                    named = true;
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
        named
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

    /// A picked book contact arrived (P5-B2-F3): its display address is
    /// set through the SAME validation as typing it (`set_address` —
    /// parsed against the wallet chain's params, so a wrong-network
    /// contact shows its error line like a typed one) and the new text
    /// reaches the field through the next [`sync`] (`uri_filled` pass —
    /// the field text is the user's source, only a push overwrites it).
    /// Only the address is replaced: the rest of the draft (amount,
    /// label, Max, preset) stays as it was — PLAN §7.2 has no
    /// reset-on-entry, so a half-filled send survives a trip elsewhere.
    /// (P6-M10: an empty Label box takes the contact's name by the
    /// known-address rule once the book has landed; a typed label stays.)
    pub fn apply_picked(&mut self, recipient: &str) {
        self.set_address(recipient);
        self.picked_text = Some(recipient.trim().to_owned());
        self.uri_filled = true;
    }

    // ------------------------------------------------------------------
    // address book (P6-M10, FINDINGS M10)

    /// The address book landed (pushed in when the Send screen is shown —
    /// [`wire_next_review`]'s `shown` handler loads it through the door).
    /// The known-address rule runs again for the address already in the
    /// box (a paste can beat the load), and the picker's rows refresh.
    pub fn apply_book(&mut self, rows: Vec<(Address, String)>) {
        self.book = rows;
        self.push_book = true;
        self.clamp_book_sel();
        self.apply_known_label();
    }

    /// The book's name for `address` (`None` = not in the book, or not a
    /// valid address on this chain).
    #[must_use]
    pub fn book_label(&self, address: &str) -> Option<&str> {
        let a = Address::parse(address.trim(), &self.params).ok()?;
        self.book
            .iter()
            .find(|(b, _)| *b == a)
            .map(|(_, l)| l.as_str())
    }

    /// The known-address rule (FINDINGS M10): an accepted address that is
    /// in the book fills the Label box with its name when the box is empty
    /// — or still holds the book's name for an earlier address — and never
    /// touches a label the user typed. A book-filled label is cleared when
    /// the address changes to one the book doesn't know (it named the old
    /// address; saving it on confirm would name the new one wrongly); an
    /// unknown address leaves an empty or typed label alone.
    fn apply_known_label(&mut self) {
        let typed = !self.label_from_book && !self.label.trim().is_empty();
        if typed {
            return;
        }
        match self.book_label(&self.address).map(str::to_owned) {
            Some(name) => {
                if self.label != name {
                    self.label = name;
                    self.push_label = true;
                }
                self.label_from_book = true;
            }
            None if self.label_from_book => {
                self.label.clear();
                self.label_from_book = false;
                self.push_label = true;
            }
            None => {}
        }
    }

    /// The picker's rows for the current search: `(name, address)` in book
    /// order, matching the search text case-insensitively in the name or
    /// the address (an empty search shows every row).
    #[must_use]
    pub fn book_rows(&self) -> Vec<(String, String)> {
        self.book_matches()
            .into_iter()
            .map(|i| {
                let (a, l) = &self.book[i];
                (l.clone(), a.display(&self.params))
            })
            .collect()
    }

    /// The book indices the search matches (book order).
    fn book_matches(&self) -> Vec<usize> {
        let q = self.book_query.trim().to_lowercase();
        if q.is_empty() {
            return (0..self.book.len()).collect();
        }
        self.book
            .iter()
            .enumerate()
            .filter(|(_, (a, l))| {
                l.to_lowercase().contains(&q) || a.display(&self.params).to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Keep the highlight on a row that exists (0 for an empty list).
    fn clamp_book_sel(&mut self) {
        let n = self.book_matches().len();
        self.book_sel = self.book_sel.min(n.saturating_sub(1));
    }

    /// The picker is open.
    #[must_use]
    pub fn book_open(&self) -> bool {
        self.book_open
    }

    /// Open or close the picker (the address-book button). Opening starts
    /// with an empty search and the first row highlighted.
    pub fn toggle_book(&mut self) {
        if self.book_open {
            self.close_book();
        } else {
            self.book_open = true;
            self.book_query.clear();
            self.book_sel = 0;
            self.push_book = true;
        }
    }

    /// Close the picker (Escape, a pick, or the Send screen shown again).
    pub fn close_book(&mut self) {
        self.book_open = false;
    }

    /// The search box is shown once the book is longer than the picker's
    /// screen ([`BOOK_ROWS_PER_SCREEN`] rows).
    #[must_use]
    pub fn book_search_shown(&self) -> bool {
        self.book.len() > BOOK_ROWS_PER_SCREEN
    }

    /// The search text changed: the rows filter and the highlight goes
    /// back to the first match.
    pub fn set_book_query(&mut self, text: &str) {
        self.book_query = text.to_owned();
        self.book_sel = 0;
        self.push_book = true;
    }

    /// The search text.
    #[must_use]
    pub fn book_query(&self) -> &str {
        &self.book_query
    }

    /// The highlighted row (an index into [`SendVm::book_rows`]).
    #[must_use]
    pub fn book_sel(&self) -> usize {
        self.book_sel
    }

    /// Move the highlight (Up = -1, Down = +1), stopping at the ends.
    pub fn move_book_sel(&mut self, delta: i32) {
        let n = self.book_matches().len();
        if n == 0 {
            self.book_sel = 0;
            return;
        }
        let step = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
        self.book_sel = if delta < 0 {
            self.book_sel.saturating_sub(step)
        } else {
            self.book_sel.saturating_add(step).min(n - 1)
        };
    }

    /// Pick row `row` of the picker (pointer, or Enter on the highlight):
    /// the address is set through the same validation as typing it, and
    /// the Label box takes the contact's name — the user chose that
    /// contact, and a different label would rename it in the book when
    /// the send confirms. The picker closes. Out of range = nothing.
    pub fn pick_book(&mut self, row: usize) -> bool {
        let Some(&i) = self.book_matches().get(row) else {
            return false;
        };
        let (address, name) = {
            let (a, l) = &self.book[i];
            (a.display(&self.params), l.clone())
        };
        self.set_address(&address);
        self.picked_text = Some(address);
        self.label = name;
        self.label_from_book = true;
        // The fields still hold the old text: the next `sync` pushes the
        // address and the label (the `apply_picked` pass).
        self.uri_filled = true;
        self.book_open = false;
        true
    }

    /// Enter in the picker: pick the highlighted row.
    pub fn choose_book(&mut self) -> bool {
        self.pick_book(self.book_sel)
    }

    /// The line the picker shows instead of rows ("" = rows to show).
    #[must_use]
    pub fn book_empty_text(&self) -> std::borrow::Cow<'static, str> {
        if self.book.is_empty() {
            crate::i18n::tr("No saved addresses yet")
        } else if self.book_open && self.book_matches().is_empty() {
            crate::i18n::tr("No matches")
        } else {
            "".into()
        }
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
        self.amount_exceeds_balance = false;
        if self.max || self.amount.trim().is_empty() {
            return; // empty = unfilled (neutral); max ignores the text
        }
        if let Err(e) = self.amount_sats_result() {
            self.amount_error = e;
        }
        // The over-balance kind is what the "Send all instead" offer keys
        // on (FINDINGS M4) — the other amount errors (parse, zero, no
        // price) are not.
        if let Some(spendable) = self.spendable {
            self.amount_exceeds_balance = self
                .amount_sats_parsed()
                .is_some_and(|sats| sats > spendable);
        }
    }

    /// The amount text parsed in the current mode (`None` = empty,
    /// unparsable, or fiat without a price) — validation-free.
    fn amount_sats_parsed(&self) -> Option<u64> {
        let text = self.amount.trim();
        if text.is_empty() {
            return None;
        }
        match self.mode {
            AmountMode::Fiat => {
                let p = self.price.as_ref()?;
                fiat_to_sats(text, p.price)
            }
            AmountMode::Rtm => parse_rtm_to_sats(text).ok(),
        }
    }

    /// The amount as sats for the current text and mode.
    fn amount_sats_result(&self) -> Result<u64, String> {
        let text = self.amount.trim();
        if self.max {
            return Ok(0);
        }
        if text.is_empty() {
            return Err(crate::i18n::tr("Enter an amount").into_owned());
        }
        let sats = match self.mode {
            AmountMode::Fiat => {
                let Some(p) = &self.price else {
                    return Err(crate::i18n::tr("No price available").into_owned());
                };
                // P6-V29a: say WHY in plain words, never echo the text.
                fiat_to_sats(text, p.price).ok_or_else(|| match parse_fiat_units(text) {
                    Err(m) => m,
                    Ok(_) if p.price.is_finite() && p.price > 0.0 => {
                        AmountProblem::TooLarge.message()
                    }
                    Ok(_) => crate::i18n::tr("No price available").into_owned(),
                })?
            }
            AmountMode::Rtm => parse_rtm_to_sats(text)?,
        };
        if sats == 0 {
            return Err(crate::i18n::tr("Amount must be more than zero").into_owned());
        }
        if let Some(spent) = self.spendable.filter(|&s| sats > s) {
            // P6-M4a (FINDINGS M4): the full sentence — it wraps in the
            // screen's error line instead of clipping at the window edge.
            return Err(crate::i18n::tr_args(
                "Not enough funds: the send needs {} RTM but only {} RTM is spendable",
                &[&rtm_display(sats), &rtm_display(spent)],
            ));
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
    ///
    /// P6-X47 (P6-X39-d1 C2, money): leaving Fiat (the switch turned off by
    /// hand) never leaves a fiat number in the box under "Amount (RTM)",
    /// where it would be read as that many RTM ("250" EUR sent as 250 RTM).
    /// It becomes the RTM amount it stood for at the form's current price
    /// (the sats Fiat mode would have sent), or the box empties when it
    /// cannot be converted; [`sync`] pushes the new text into the box once.
    ///
    /// P6-X47 review C1 (money): turning Fiat on empties a typed RTM number,
    /// so it is never read as fiat, and so never converted back as one ("250"
    /// RTM must not come back as "2.5" after Fiat on and off).
    #[must_use]
    pub fn set_mode(&mut self, mode: AmountMode) -> AmountMode {
        let refused = mode == AmountMode::Fiat && self.price.is_none();
        let next = if refused { AmountMode::Rtm } else { mode };
        if self.mode == AmountMode::Fiat && next == AmountMode::Rtm {
            self.fiat_text_to_rtm();
        } else if self.mode == AmountMode::Rtm
            && next == AmountMode::Fiat
            && !self.amount.trim().is_empty()
        {
            self.amount.clear();
            self.push_amount = true;
        }
        self.mode = next;
        if refused {
            self.amount_error = crate::i18n::tr("No price available").into_owned();
        } else {
            self.revalidate_amount();
        }
        self.mode
    }

    /// The typed fiat number as the RTM box text at the form's price ("" when
    /// there is no price or the text is not an amount). See [`Self::set_mode`].
    fn fiat_text_to_rtm(&mut self) {
        let text = self.amount.trim();
        if text.is_empty() {
            return;
        }
        let price = self.price.as_ref().map(|p| p.price);
        self.amount = price
            .and_then(|p| fiat_to_sats(text, p))
            .map(format_rtm)
            .unwrap_or_default();
        self.push_amount = true;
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
            Ok(sats) => crate::i18n::tr_args(
                "{} sats · {} RTM",
                &[&super::format::group_digits(sats), &rtm_display(sats)],
            ),
            Err(_) => String::new(),
        }
    }

    /// Switch to Send all (decision 2): the amount field goes idle and
    /// Core sizes the sweep; the error line clears either way.
    ///
    /// P6-V05 (Fable 005, the owner's rule — replaces P6-M4a's after-fee
    /// hand-back): turning it OFF returns the box to the amount the user
    /// had typed. The typed text is never overwritten while Send all is
    /// on (the box shows [`Self::shown_amount`]); [`sync`] pushes it back
    /// into the box once. Fee included keeps the user's own choice
    /// (Fable 003): it shows on while Send all is on and returns to that
    /// choice when Send all goes off.
    pub fn set_max(&mut self, on: bool) {
        // P6-X76a: no Send all for a future send (its switch is off).
        if on && self.future_mode {
            return;
        }
        // The box last showed the sweep amount (or "…" while the preview
        // was pending) — hand it the amount the next request will use, so
        // the box and the request never disagree.
        if !on && self.max {
            self.push_amount = true;
        }
        self.max = on;
        self.revalidate_amount();
    }

    /// Send all is on (the request sends `SendAmount::Max`).
    #[must_use]
    pub fn is_max(&self) -> bool {
        self.max
    }

    /// P6-M4c: turn Fee included on or off for a typed amount.
    ///
    /// P6-V05 (Fable 003, reverses P6-M4c's exclusion): while Send all is
    /// on the switch is locked on (Send all already pays the fee out of
    /// the amount) — a toggle event then changes nothing, and Send all
    /// stays on.
    pub fn set_fee_included(&mut self, on: bool) {
        // P6-X76a: nor Fee included for a future send (its switch is off).
        if self.max || (on && self.future_mode) {
            return;
        }
        self.fee_included = on;
        self.revalidate_amount();
    }

    /// The user's own Fee included choice (with a typed amount the
    /// request sends `SendAmount::FeeIncluded`; Send all sends `Max`
    /// whatever this says).
    #[must_use]
    pub fn is_fee_included(&self) -> bool {
        self.fee_included
    }

    /// P6-V05 (Fable 003): what the Fee included switch SHOWS — on while
    /// Send all is on (the sweep's fee comes out of the amount), else the
    /// user's own choice.
    #[must_use]
    pub fn fee_included_shown(&self) -> bool {
        self.max || self.fee_included
    }

    /// The box's text (Fable 005): the after-fee sweep amount while Send
    /// all is on ("" while the preview is pending — the box shows "…"),
    /// else the typed amount.
    #[must_use]
    pub fn shown_amount(&self) -> String {
        if self.max {
            self.sweep_amount_text()
        } else {
            self.amount.clone()
        }
    }

    /// The line under the switches while the Fee included switch shows on
    /// ("" = off) — with Send all on the total is the spendable balance.
    #[must_use]
    pub fn fee_included_hint(&self) -> std::borrow::Cow<'static, str> {
        if self.fee_included_shown() {
            crate::i18n::tr(
                "The fee comes out of this amount: it is the total that leaves your wallet",
            )
        } else {
            "".into()
        }
    }

    /// A send was confirmed: Fee included is off for the next one
    /// (P6-M4c — off for every new send), and an old "Send again at
    /// Priority" offer goes (P6-V06).
    ///
    /// P6-X31-d1 (C5): the send count moves on too, so a Priority re-draft
    /// asked for an older refused payment lands stale
    /// ([`Self::land_priority_redraft_at`]). An asset send that completes
    /// comes through here as well (`land_confirm`).
    pub fn send_confirmed(&mut self) {
        self.fee_included = false;
        self.priority_offer = None;
        self.send_epoch = self.send_epoch.wrapping_add(1);
    }

    // ------------------------------------------------------------------
    // "Send again at Priority" (P6-V06, finding 004, the owner, 11-22)

    /// Land Core's Priority re-draft of a send the network refused for its
    /// fee ([`request_priority_redraft`]): a draft (over EXACTLY the refused
    /// transaction's inputs — Core's rule) becomes the offer, with
    /// `request` (the refused send's) at the Priority rate as the review's
    /// base request; a refusal (the coins are not all available any more,
    /// a send in flight holds one, it was already at Priority, or it was
    /// not a plain send) leaves no offer — the refusal text stands alone.
    pub fn land_priority_redraft(&mut self, request: SendRequest, res: Result<Draft, CoreError>) {
        self.priority_offer = res.ok().map(|draft| PriorityOffer {
            draft,
            request: SendRequest {
                fee_rate_sats_per_vb: FeePreset::Priority.rate(),
                ..request
            },
        });
    }

    /// P6-X31-R (C6): the form's send count, read when a Priority re-draft
    /// is asked for ([`request_priority_redraft`]).
    #[must_use]
    pub fn send_epoch(&self) -> u64 {
        self.send_epoch
    }

    /// P6-X31-R (C6): [`Self::land_priority_redraft`] for a re-draft asked
    /// at `epoch`. If the form started another send since (a Next, or a
    /// sheet left while sending), the result is dropped: the offer would
    /// belong to an older refused payment than the one the user made last.
    /// Returns whether it was applied.
    pub fn land_priority_redraft_at(
        &mut self,
        epoch: u64,
        request: SendRequest,
        res: Result<Draft, CoreError>,
    ) -> bool {
        if epoch != self.send_epoch {
            return false;
        }
        self.land_priority_redraft(request, res);
        true
    }

    /// The "Send again at Priority" button shows. P6-X31 (fix-check a2
    /// Gemini F1): never while a send is out (a late re-draft, or an asset
    /// send left by Home): its sheet would offer a second Confirm beside
    /// the send Core still holds. The offer waits behind the guard.
    #[must_use]
    pub fn priority_offer_shown(&self) -> bool {
        self.priority_offer.is_some() && !self.in_flight
    }

    /// Take the offer (single use): the re-draft and the request the
    /// review keeps for it.
    pub fn take_priority_offer(&mut self) -> Option<(Draft, SendRequest)> {
        self.priority_offer.take().map(|o| (o.draft, o.request))
    }

    /// P6-V06-F1: the wallet locked — the offer goes (Core forgets its
    /// drafts and the refused send on lock, so the button could only fail).
    ///
    /// P6-X31-d1 (C5): the send count moves on, so a re-draft Core finished
    /// just before the lock lands stale and leaves no offer for a draft
    /// Core has dropped. A Next draft still out is stale the same way
    /// ([`land_plain_draft`] drops it by its count and frees nothing), so
    /// its guard ends here; a send left on its sheet keeps the form
    /// (`show_lock` cancels an open sheet before this runs).
    pub fn on_lock(&mut self) {
        self.priority_offer = None;
        self.send_epoch = self.send_epoch.wrapping_add(1);
        self.end_late_draft();
    }

    /// P6-X47 (P6-X31-d2 C1): the asset form's Send was pressed — a later
    /// send than any Next draft still out. The count moves on, so that
    /// draft lands stale ([`land_plain_draft`] drops it): the asset sheet's
    /// Cancel clears the sheet's asset context, and without the move the
    /// old Next draft would then open the plain sheet unasked. Its guard
    /// ends here as on a lock (a left send keeps the form). A Priority
    /// offer that has landed stays (the asset send does not replace it); a
    /// Priority re-draft still out lands stale with the count and is dropped.
    pub fn asset_send_started(&mut self) {
        self.send_epoch = self.send_epoch.wrapping_add(1);
        self.end_late_draft();
    }

    /// P6-V06-F1: a confirm came back `UnknownDraft` — Core no longer knows
    /// its drafts, so a waiting offer (a draft too) is dead and goes.
    /// Every other outcome leaves the offer to its own rules.
    pub fn confirm_failed(&mut self, e: &CoreError) {
        if matches!(e, CoreError::UnknownDraft) {
            self.priority_offer = None;
        }
    }

    // ------------------------------------------------------------------
    // Send-all preview (P6-M4a, FINDINGS M4/M11)
    //
    // The GUI never does coin or fee math: the fee and the after-fee
    // amount come from a real `Core::draft_send` with `SendAmount::Max`
    // (a draft — nothing is broadcast; Core's drafts expire on their
    // own). The door that fires it is wired in `wire_next_review`;
    // headless tests land it through `apply_sweep_preview`
    // directly. While the preview is pending the read-only box shows
    // "…"; while it is stale (its inputs moved) it goes back to "…".

    /// Below this, a sweep's payment output is sub-dust and Core refuses
    /// it (`rl_core::api::DUST_SATS` — rl-wallet's `DUST_P2PKH`, 546 sat,
    /// P2PKH at the 3,000 sat/kB dust relay rate; P6-V06, finding 068 item
    /// 2: read, never copied). The offer must not suggest a sweep Core
    /// would refuse; Core stays authoritative — its preview draft makes
    /// the same refusal.
    const SWEEP_DUST_SATS: u64 = rl_core::api::DUST_SATS;

    /// The inputs a Send-all preview depends on (see [`SweepInputs`]).
    fn sweep_inputs(&self) -> SweepInputs {
        SweepInputs {
            address: self.address.clone(),
            preset_index: preset_index(self.preset),
            custom_rate: self.custom_rate,
            spendable: self.spendable,
        }
    }

    /// The last preview still matches the current inputs.
    fn sweep_is_fresh(&self) -> bool {
        self.sweep
            .as_ref()
            .is_some_and(|p| p.inputs == self.sweep_inputs())
    }

    /// The fee the sweep pays (sats) — fresh previews only.
    #[must_use]
    pub fn sweep_fee_sats(&self) -> Option<u64> {
        self.sweep
            .as_ref()
            .filter(|p| p.inputs == self.sweep_inputs())
            .map(|p| p.fee_sats)
    }

    /// The amount the recipient gets after the fee (sats) — fresh only.
    #[must_use]
    pub fn sweep_amount_sats(&self) -> Option<u64> {
        self.sweep
            .as_ref()
            .filter(|p| p.inputs == self.sweep_inputs())
            .map(|p| p.amount_sats)
    }

    /// The after-fee amount as RTM text ("" = the preview hasn't landed
    /// or is stale — the screen shows "…" in the read-only box).
    #[must_use]
    pub fn sweep_amount_text(&self) -> String {
        self.sweep_amount_sats().map(format_rtm).unwrap_or_default()
    }

    /// The Fee row under the box while Send all is on (P6-V05, Fable
    /// 002): the preview's fee as a display amount ("…" until a fresh
    /// preview lands).
    #[must_use]
    pub fn sweep_fee_text(&self) -> String {
        self.sweep_fee_sats()
            .map(amount_display)
            .unwrap_or_else(|| "… RTM".into())
    }

    /// The Total row under the box while Send all is on: the total IS
    /// the spendable balance (FINDINGS M11; "…" until the balance lands).
    #[must_use]
    pub fn sweep_total_text(&self) -> String {
        self.spendable
            .map(amount_display)
            .unwrap_or_else(|| "… RTM".into())
    }

    /// The `SendRequest` for a Send-all preview draft: a valid address
    /// and (for custom) a valid rate are required — `None` = don't fire.
    #[must_use]
    pub fn sweep_request(&self) -> Option<SendRequest> {
        if self.address.is_empty() || !self.address_error.is_empty() {
            return None;
        }
        if self.preset == FeePreset::Custom && !self.custom_error.is_empty() {
            return None;
        }
        let to = Address::parse(&self.address, &self.params).ok()?;
        Some(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: self.request_fee_rate(),
            future: None,
        })
    }

    /// Whether a Send-all preview draft should (re)fire right now: the
    /// form asks for it (Send all on, or the over-balance error needs
    /// the fee for the offer), the inputs are complete, and no preview
    /// is fresh or in flight.
    #[must_use]
    pub fn wants_sweep_preview(&self) -> bool {
        (self.max || self.amount_exceeds_balance)
            && self.spendable.is_some_and(|s| s > 0)
            && self.sweep_request().is_some()
            && !self.sweep_in_flight
            && !self.sweep_is_fresh()
    }

    /// A preview `draft_send` is leaving through the door (the
    /// double-fire guard — [`Self::wants_sweep_preview`] stays false
    /// until the result lands). Stamps the inputs it was built for.
    pub fn begin_sweep_preview(&mut self) {
        self.sweep_in_flight = true;
        self.in_flight_inputs = Some(self.sweep_inputs());
    }

    /// A preview draft landed (nothing is broadcast — the draft expires
    /// on its own). A STALE landing (its inputs moved while it was in
    /// flight, or none were stamped) is dropped: the box stays "…" until
    /// a fresh one lands.
    pub fn apply_sweep_preview(&mut self, fee_sats: u64, amount_sats: u64) {
        self.sweep_in_flight = false;
        let fired_for = self.in_flight_inputs.take();
        let inputs = self.sweep_inputs();
        // Stale: the result was computed for other inputs than the form
        // holds now (or a test landed one without firing) — drop it.
        if fired_for.as_ref() != Some(&inputs) {
            return;
        }
        if self.sweep_is_fresh() {
            return; // a newer preview already covers the current inputs
        }
        self.sweep = Some(SweepPreview {
            inputs,
            fee_sats,
            amount_sats,
        });
    }

    /// A preview draft failed (locked wallet, sub-dust, no coins, …):
    /// the fee is unknown again (the box keeps "…"). Silent by design —
    /// the same error surfaces when the user presses Next.
    pub fn sweep_preview_failed(&mut self) {
        self.sweep_in_flight = false;
        self.in_flight_inputs = None;
        if self.sweep_is_fresh() {
            self.sweep = None;
        }
    }

    /// A preview draft was refused: as [`Self::sweep_preview_failed`], and
    /// P6-V26 (finding 026 part b) — a Send all that Core refuses as too
    /// many small coins for one transaction (`TxTooLarge`), built for the
    /// form as it still is, offers "Open Input Consolidation".
    pub fn sweep_preview_refused(&mut self, e: &CoreError) {
        let current = self.in_flight_inputs.as_ref() == Some(&self.sweep_inputs());
        self.sweep_preview_failed();
        if current && self.max && matches!(e, CoreError::TxTooLarge { .. }) {
            self.set_too_many_coins();
        }
    }

    /// The over-balance error offers "Send all instead": the typed
    /// amount exceeds the balance, Send all is off, and a fresh sweep
    /// would still pay the recipient ABOVE dust (Core's own sub-dust
    /// refusal line — `amount < DUST_P2PKH`).
    #[must_use]
    pub fn offer_send_all(&self) -> bool {
        self.amount_exceeds_balance
            && !self.max
            // P6-X76a: a future send has no Send all to offer.
            && !self.future_mode
            && self
                .sweep_fee_sats()
                .and_then(|fee| self.spendable.and_then(|s| s.checked_sub(fee)))
                .is_some_and(|a| a > Self::SWEEP_DUST_SATS)
    }

    // ------------------------------------------------------------------
    // price and balance (pushed in by the caller — P5-A3-2)

    /// A fresh price (from `Core::fiat_price`); `None` disengages fiat.
    ///
    /// P6-X39 (review C1, money): a price that goes away while the form is
    /// in Fiat mode takes the typed number with it. The text was a fiat
    /// amount; left in the box under "Amount (RTM)" it would validate as
    /// that many RTM on the next price or balance update ("250" EUR sent as
    /// 250 RTM). The box empties ([`sync`] pushes it once) and the error
    /// line says why.
    pub fn apply_price(&mut self, price: Option<FiatPrice>) {
        let none = price.is_none();
        self.price = price;
        if none && self.mode == AmountMode::Fiat {
            self.mode = AmountMode::Rtm;
            if !self.amount.is_empty() {
                self.amount.clear();
                self.push_amount = true;
            }
            self.amount_exceeds_balance = false;
            self.amount_error = crate::i18n::tr("No price available").into_owned();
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

    /// The spendable balance as RTM display text, thousands grouped
    /// (P6-V05, Fable 033a — the screen adds " RTM"; "" until fetched).
    #[must_use]
    pub fn spendable_text(&self) -> String {
        self.spendable.map(rtm_display).unwrap_or_default()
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

    /// Set the custom rate text (parsed in Core's range,
    /// `FEE_RATE_MIN_SAT_PER_VB..=FEE_RATE_MAX_SAT_PER_VB` = 1..=1000;
    /// P6-V06, finding 068 item 2). Returns the error line.
    pub fn set_custom_rate(&mut self, text: &str) -> &str {
        match text.trim().parse::<u32>() {
            Ok(n) if CUSTOM_RATE_RANGE.contains(&n) => {
                self.custom_rate = n;
                self.custom_error.clear();
            }
            _ => {
                self.custom_error =
                    crate::i18n::tr_args("Fee must be {} sat/vB", &[custom_rate_span().as_str()]);
            }
        }
        &self.custom_error
    }

    /// The custom rate's error line ("" = ok).
    #[must_use]
    pub fn custom_error(&self) -> &str {
        &self.custom_error
    }

    /// The line under the preset row (P6-UI2a): the rate named, e.g.
    /// `"Minimum · 1 sat/vB (wallet default)"`. A custom rate that has not been
    /// validated (the field still holds an error) has no rate to name — its
    /// caption stays the plain `"<rate> sat/vB"` (today's line) so the screen
    /// never claims a rate the request won't use.
    #[must_use]
    pub fn rate_text(&self) -> String {
        match self.preset {
            FeePreset::Custom if !self.custom_error.is_empty() => {
                crate::i18n::tr_args("{} sat/vB", &[&self.custom_rate.to_string()])
            }
            preset => preset.rate_text(self.custom_rate),
        }
    }

    /// The `fee_rate_sats_per_vb` for [`Self::build_request`]: **Minimum
    /// sends `None`** (the wallet default applies), the named presets their
    /// exact rates; custom only when its rate is valid (decision 3).
    #[must_use]
    pub fn request_fee_rate(&self) -> Option<u32> {
        match self.preset {
            FeePreset::Minimum => None,
            FeePreset::Custom => (self.custom_error.is_empty()).then_some(self.custom_rate),
            other => other.rate(),
        }
    }

    // ------------------------------------------------------------------
    // label + next (decision 4)

    /// The label field (the URI's `label` param lands here too). A label
    /// edit is the user's own (P6-M10: the known-address rule never
    /// overwrites it).
    pub fn set_label(&mut self, text: &str) {
        self.label = text.to_owned();
        self.label_from_book = false;
    }

    /// The label text.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// P6-X153: the wallet's first scan runs, so Core refuses every send
    /// (`CoreError::FirstScanPending`): Next is off and says why.
    pub fn set_first_scan(&mut self, on: bool) {
        self.first_scan = on;
    }

    /// Next is enabled only with a valid address AND a valid amount (max
    /// counts as a valid amount) — and, while the custom preset is
    /// selected, a valid custom rate (P5-FX-009: an invalid rate — 0, not a
    /// number, over the wallet's maximum — blocks Next with its error
    /// line) — while nothing is in flight.
    #[must_use]
    pub fn can_next(&self) -> bool {
        if self.in_flight || self.first_scan {
            return false;
        }
        if self.address.is_empty() || !self.address_error.is_empty() {
            return false;
        }
        if !self.max && (self.amount.trim().is_empty() || !self.amount_error.is_empty()) {
            return false;
        }
        if self.preset == FeePreset::Custom && !self.custom_error.is_empty() {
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
        } else if self.fee_included {
            // P6-M4c: the typed amount is the total; Core takes the fee
            // out of the recipient's share (P6-M4b).
            SendAmount::FeeIncluded(self.amount_sats_result().ok()?)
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
        self.send_epoch = self.send_epoch.wrapping_add(1);
    }

    /// The `draft_send` result landed; the form keeps its values so the
    /// sheet (P5-A3-2) can confirm or the user can retry. Also the end of
    /// a send left while it ran (`land_confirm`, the sheet's cancel).
    pub fn end_draft(&mut self) {
        self.in_flight = false;
        self.left_send_out = false;
    }

    /// P6-X31-R (C2): a sheet was left while its Confirm ran. The form
    /// stays frozen until that send's result lands ([`Self::end_draft`]).
    pub fn hold_for_left_send(&mut self) {
        self.begin_draft();
        self.left_send_out = true;
    }

    /// P6-X31-R (C2): a send left while it ran is still out.
    #[must_use]
    pub fn left_send_out(&self) -> bool {
        self.left_send_out
    }

    /// P6-X31-R (C2): a late draft ended (it failed, or the sheet could not
    /// take it). The form unfreezes, unless a left send is still out: its
    /// own result frees the form, never a draft.
    pub fn end_late_draft(&mut self) {
        if !self.left_send_out {
            self.in_flight = false;
        }
    }

    /// A draft is in flight (Next disabled).
    #[must_use]
    pub fn draft_in_flight(&self) -> bool {
        self.in_flight
    }
}

// ---------------------------------------------------------------------------
// Slint wiring (the lock screen's pattern — src/vm/mod.rs's `wire`)

/// Core's warning line for a Fee included draft (P6-M4b, rl-core
/// send.rs: `fee included: total N sat = recipient N sat + fee N sat …`)
/// — the review sheet replaces it with its own three rows (P6-M4c).
const FEE_INCLUDED_WARNING_PREFIX: &str = "fee included: total ";

/// Core's futures-fee warning line (rl-core send.rs: `this future costs N
/// RTM in network fees on top of the miner fee`). Core words it for every
/// future, even where the network has no special fee (regtest: 0) — the
/// review sheet shows it only for a fee above zero (P6-X59).
const FUTURE_FEE_WARNING_PREFIX: &str = "this future costs ";

/// Core's mint-fee warning line (rl-core `asset_issue.rs`: `minting costs N
/// RTM in network fees on top of the miner fee`): the mint review shows the
/// same number as its `Mint fee` row (P6-AS10).
const MINT_FEE_WARNING_PREFIX: &str = "minting costs ";

/// Core's create-fee warning line (rl-core `asset_issue.rs`: `creating this
/// asset costs N RTM in network fees on top of the miner fee`): the create
/// review shows the same number as its `Creation fee` row (P6-AS9b).
const CREATE_FEE_WARNING_PREFIX: &str = "creating this asset costs ";

/// What a Send all leaves in the wallet, one line per kind (P6-L8). Core
/// names every coin, for the command line ("sweep left one asset coin in
/// place on R… — spend it with `asset send`"): a wallet with fifty of them
/// had fifty bars on the sheet.
const LEFT_ASSETS: &str = "Sending assets requires RTM for the transaction fee. If you send all your RTM without sending your assets first, you will have to send RTM back to this wallet to move them later.";
const LEFT_FROZEN: &str = "Frozen coins stay in this wallet.";
const LEFT_MATURING: &str = "Maturing coins stay in this wallet.";
const LEFT_FUTURES: &str = "Coins locked in futures stay in this wallet.";
const LEFT_OTHER: &str = "Coins that can't be spent yet stay in this wallet.";

/// A Send all with nothing to send (P6-L8): Core's refusal names every coin.
const NOTHING_TO_SEND: &str = "This wallet has no coins it can send right now.";
/// How that refusal starts (rl-core send.rs).
const NOTHING_TO_SEND_PREFIX: &str = "no spendable coins to send";

/// The sheet's line for one of Core's "sweep left one … coin in place on …"
/// warnings (rl-core send.rs, `sweep_skip_note`); `None` for any other.
fn left_in_wallet(warning: &str) -> Option<&'static str> {
    let (kinds, _) = warning
        .strip_prefix("sweep left one ")?
        .split_once(" coin in place on ")?;
    let is = |kind: &str| kinds.split('+').any(|k| k == kind);
    Some(if is("asset") {
        LEFT_ASSETS
    } else if is("frozen") {
        LEFT_FROZEN
    } else if is("immature") {
        LEFT_MATURING
    } else if is("future-locked") {
        LEFT_FUTURES
    } else {
        LEFT_OTHER
    })
}

/// The fee preset's index on the form (0 minimum · 1 priority · 2 custom —
/// the order of `SendForm.preset-index` in ui/screens/send.slint; P6-V06).
fn preset_index(preset: FeePreset) -> i32 {
    match preset {
        FeePreset::Minimum => 0,
        FeePreset::Priority => 1,
        FeePreset::Custom => 2,
    }
}

/// The preset a preset-row click selected (out of range = ignore).
fn preset_from_index(index: i32) -> Option<FeePreset> {
    match index {
        0 => Some(FeePreset::Minimum),
        1 => Some(FeePreset::Priority),
        2 => Some(FeePreset::Custom),
        _ => None,
    }
}

/// The offer line above the "Send again at Priority" button (P6-V06): why
/// the button is safe — it spends the same coins.
fn priority_offer_text() -> std::borrow::Cow<'static, str> {
    crate::i18n::tr(
        "Sending again at Priority spends the same coins, so only one of the two can ever go through.",
    )
}

/// The button: "Send again at Priority (2 sat/vB)" — the rate read from
/// Core's presets (P6-V06).
fn priority_again_text() -> String {
    let name = crate::i18n::tr(FeePreset::Priority.name());
    let rate = FeePreset::Priority.rate().unwrap_or_default().to_string();
    crate::i18n::tr_args("Send again at {} ({} sat/vB)", &[name.as_ref(), &rate])
}

/// The custom fee range in sat/vB — Core's, read from `rl_core::api`
/// (P6-V06, finding 068 item 2: the one definition lives in rl-wallet).
const CUSTOM_RATE_RANGE: std::ops::RangeInclusive<u32> =
    rl_core::api::FEE_RATE_MIN_SAT_PER_VB..=rl_core::api::FEE_RATE_MAX_SAT_PER_VB;

/// The custom range as the form writes it: `"1–1000"` (the error line and
/// the Custom field's placeholder).
fn custom_rate_span() -> String {
    format!(
        "{}–{}",
        rl_core::api::FEE_RATE_MIN_SAT_PER_VB,
        rl_core::api::FEE_RATE_MAX_SAT_PER_VB
    )
}

/// Push every VM state the screen renders onto the `SendForm` global
/// (errors, fiat state, preset row, rate line, spendable line, the Next
/// gate).
///
/// Field values are pushed only right after a URI fill or a pick
/// (`uri_filled`); otherwise the two-way bindings already hold the same
/// text, and an invalid address must not clear what the user typed (the VM
/// keeps `""` for it, the field keeps the raw text — the error line does
/// the talking). Out-of-band VM changes
/// (`apply_price`, `set_spendable`) don't push themselves — the caller syncs
/// once after they land (production: when the `Core` snapshot arrives;
/// tests: directly).
pub fn sync(app: &App, vm: &mut SendVm) {
    let g = app.global::<SendForm>();
    if vm.uri_filled {
        // P6-V01 (Fable 001): with the two-way kit binding these writes now
        // reach the boxes — a pick or a pasted URI REPLACES the typed text
        // (the old one-way binding kept showing it while the VM sent to the
        // picked address).
        let address = vm
            .picked_text
            .take()
            .unwrap_or_else(|| vm.address().to_owned());
        g.set_address_value(address.into());
        g.set_amount_value(vm.amount().into());
        g.set_label_value(vm.label().into());
        vm.uri_filled = false;
    }
    // P6-M10: the known-address rule filled (or cleared) the Label box.
    if vm.push_label {
        g.set_label_value(vm.label().into());
        vm.push_label = false;
    }
    // P6-M10: the address-book picker (rows only when they changed — every
    // field edit syncs, and a fresh model rebuilds the rows).
    g.set_book_open(vm.book_open());
    if vm.push_book {
        let rows = vm.book_rows();
        let labels: Vec<SharedString> = rows.iter().map(|(l, _)| l.as_str().into()).collect();
        let addresses: Vec<SharedString> = rows.iter().map(|(_, a)| a.as_str().into()).collect();
        g.set_book_labels(ModelRc::new(VecModel::from(labels)));
        g.set_book_addresses(ModelRc::new(VecModel::from(addresses)));
        vm.push_book = false;
    }
    g.set_book_sel(i32::try_from(vm.book_sel()).unwrap_or(i32::MAX));
    g.set_book_screen_rows(i32::try_from(BOOK_ROWS_PER_SCREEN).unwrap_or(i32::MAX));
    g.set_book_search_shown(vm.book_search_shown());
    g.set_book_empty_text(vm.book_empty_text().as_ref().into());
    if g.get_book_query().as_str() != vm.book_query() {
        g.set_book_query(vm.book_query().into());
    }
    // P6-V05 (Fable 005): Send all went off — the box shows the typed
    // amount again (the one the next request sends).
    if vm.push_amount {
        g.set_amount_value(vm.amount().into());
        vm.push_amount = false;
    }
    // A refused fiat toggle snaps back (`set_mode` returns Rtm without a
    // price — the global was already flipped by the two-way binding).
    g.set_fiat_mode(vm.mode() == AmountMode::Fiat);
    // Max is two-way with the toggle, but the VM flips it too (P5-FX-009:
    // a pasted URI carrying an amount turns Max off) — push it.
    g.set_max(vm.is_max());
    // P6-X76a: the form sends a future (title, line, switches off).
    g.set_future_mode(vm.future_mode());
    // P6-M4c: two-way with its switch (off after a confirmed send).
    // P6-V05 (Fable 003): the switch SHOWS on — and is locked — while
    // Send all is on; off again, it shows the user's own choice.
    g.set_fee_included(vm.fee_included_shown());
    g.set_fee_included_hint(vm.fee_included_hint().as_ref().into());
    g.set_address_error(crate::i18n::tr_dyn(vm.address_error()).into());
    g.set_amount_error(crate::i18n::tr_dyn(vm.amount_error()).into());
    g.set_fiat_available(vm.price().is_some());
    g.set_fiat_result(vm.fiat_rtm_text().into());
    g.set_preset_index(preset_index(vm.preset()));
    g.set_rate_text(vm.rate_text().into());
    g.set_custom_error(vm.custom_error().into());
    g.set_custom_placeholder(custom_rate_span().into());
    // P6-V06: the "Send again at Priority" offer (texts from the VM).
    g.set_priority_offer(vm.priority_offer_shown());
    g.set_priority_offer_text(priority_offer_text().as_ref().into());
    g.set_priority_again_text(priority_again_text().into());
    // The spendable line: fire `spendable-text-changed` only when the
    // text MOVED (the VM marks a preview fired for the old balance
    // stale; firing on every sync would churn drafts).
    let spendable = vm.spendable_text();
    if g.get_spendable_text().as_str() != spendable {
        g.set_spendable_text(spendable.into());
        g.invoke_spendable_text_changed();
    }
    // P6-M4a: the over-balance error's offer; P6-V05 (Fable 002): the
    // Fee and Total rows under the box (shown while Send all is on).
    g.set_offer_send_all(vm.offer_send_all());
    // P6-V26 (finding 026 part b): the too-many-coins refusal's offer.
    g.set_offer_consolidation(vm.offer_consolidation());
    g.set_sweep_fee(vm.sweep_fee_text().into());
    g.set_sweep_total(vm.sweep_total_text().into());
    // While Send all is on the (disabled, read-only) box shows what the
    // recipient gets after the fee — push it into the two-way value (the
    // disabled field never reports an edit, and the VM keeps the typed
    // text for when Send all goes off — Fable 005).
    if vm.is_max() {
        g.set_amount_value(vm.shown_amount().into());
    }
    g.set_next_enabled(vm.can_next());
    g.set_off_reason(messages::while_first_scan(
        vm.first_scan,
        messages::FIRST_SCAN_PENDING,
    ));
}

/// Hook the `SendForm` global's callbacks to the VM: every user edit reaches
/// the VM and `sync` pushes the result state back. The closures capture only
/// the shared VM — never the window — so the callback table does not pin the
/// app (cookbook pattern 3/4 wiring; poison recovery like vm/mod.rs's
/// `with_vm`).
///
/// `next-pressed` builds the request and arms the form's in-flight
/// guard (the double-send guard — Next stays disabled while
/// `in_flight`). The app bootstrap additionally calls
/// [`wire_next_review`] (P5-A3-2), whose registration replaces this
/// handler with the real `Core::draft_send` + sheet.
///
/// Concrete over the app root: `ComponentHandle::global` is bound to its
/// component (`T: Global<'a, Self>`), so it cannot be generic — the test
/// window drives the same `App` at route 9 (the send screen), and P5-A3-2
/// calls this from the app bootstrap.
pub fn wire(app: &Rc<App>, vm: &Arc<Mutex<SendVm>>) {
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
        .on_fee_included_toggled(move |on: bool| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_fee_included(on);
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
    wire_book(app, vm);
}

/// P6-M10 (FINDINGS M10): the address-book picker's callbacks — the button
/// opens/closes it, the search filters, arrows move the highlight, Enter
/// or a row click picks (address + label), Escape closes. Every rule is
/// the VM's; the screen only reports the key or the row.
/// [`wire_next_review`] re-registers the two picks so a pick can fire the
/// Send-all preview like an address edit.
fn wire_book(app: &Rc<App>, vm: &Arc<Mutex<SendVm>>) {
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_book_toggled(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        guard.toggle_book();
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_book_closed(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        guard.close_book();
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_book_moved(move |delta: i32| {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        guard.move_book_sel(delta);
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>()
        .on_book_search_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_book_query(text.as_str());
            sync(&a, &mut guard);
        });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_book_picked(move |row: i32| {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(row) = usize::try_from(row) {
            guard.pick_book(row);
        }
        sync(&a, &mut guard);
    });
    let a = app.clone();
    let v = vm.clone();
    app.global::<SendForm>().on_book_chosen(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        guard.choose_book();
        sync(&a, &mut guard);
    });
}

/// P6-M10: load the address book through the door (the Send screen was
/// shown); the rows land on the UI thread through [`apply_book_result`].
fn load_book(app: &Rc<App>, send_vm: &Arc<Mutex<SendVm>>, door: &Arc<dyn ReviewDoor>) {
    let weak = app.as_weak();
    let s = Arc::clone(send_vm);
    door.address_book(Box::new(move |res| {
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            apply_book_result(&app, &s, res);
        });
    }));
}

/// P6-M10: the address-book load landed (the `invoke_from_event_loop` body
/// of the `shown` handler's load — the headless UI tests call it
/// directly): the rows reach the form VM (the picker and the known-address
/// rule) and the form syncs. A failed load keeps the previous book (the
/// picker shows what it had; nothing else depends on it).
pub fn apply_book_result(
    app: &App,
    send_vm: &Arc<Mutex<SendVm>>,
    res: Result<Vec<(Address, String)>, CoreError>,
) {
    let mut guard = send_vm.lock().unwrap_or_else(|p| p.into_inner());
    match res {
        Ok(rows) => guard.apply_book(rows),
        Err(e) => tracing::warn!("address book for the Send form failed: {e}"),
    }
    sync(app, &mut guard);
}

// ---------------------------------------------------------------------------
// amount parsing: `rl_core::amount`'s one rule (P6-V30), the GUI's wording

/// Parse a plain RTM decimal (`1.5`, `3`, `.5`, `0.00000001`) into sats
/// (value × 10^8): `rl_core::amount::parse`, the rule the CLI's `--amount`
/// and the asset form share (up to 8 decimal places, digits only, overflow
/// refused).
pub fn parse_rtm_to_sats(s: &str) -> Result<u64, String> {
    rl_core::amount::parse(s).map_err(AmountProblem::of)
}

/// Parse a fiat amount (same decimal shape, ≤ 8 places) into integer units
/// at 10^-8 scale — the fixed-point input for [`fiat_to_sats`].
pub fn parse_fiat_units(s: &str) -> Result<u128, String> {
    rl_core::amount::parse_units(s, rl_core::amount::DECIMALS).map_err(AmountProblem::of)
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
/// `1.23456789`, `200000000` → `2`) — the text that goes INTO the amount
/// box (the parser rejects ","; P6-V05, Fable 033a). Every label, row and
/// error on the Send form and the review sheet uses [`rtm_display`] /
/// [`amount_display`] instead (the grouped form Home uses).
#[must_use]
pub fn format_rtm(sats: u64) -> String {
    rl_core::amount::format(sats)
}

/// The display number for an RTM amount, without the unit (the screen or
/// the sentence adds " RTM"): thousands grouped, trailing zeros trimmed,
/// 8 decimals at most — `format::rtm_amount`, the form Home uses
/// (P6-V05, Fable 033a: one display format on Send and the review sheet).
#[must_use]
pub fn rtm_display(sats: u64) -> String {
    super::format::rtm_amount(sats).0
}

/// [`rtm_display`] with the unit: `"1,234,567.5 RTM"`.
#[must_use]
pub fn amount_display(sats: u64) -> String {
    super::format::amount_string(sats)
}

// ---------------------------------------------------------------------------
// Review sheet (P5-A3-2): what Core drafted, "Make this a Future", confirm

/// The long-lock thresholds (P4F-1) — the same values as rl-core's
/// `send.rs` `long_lock_needed`: strictly GREATER than one year
/// (31 536 000 s / 262 800 blocks at the 2-minute target) needs at least
/// `OverOneYear`, strictly greater than ten years (315 360 000 s /
/// 2 628 000 blocks) `OverTenYears`. Exactly-at values stay in the lower
/// tier (Core's `draft_send` enforces the same rule).
const YEAR_SECONDS: i64 = 31_536_000;
const TEN_YEAR_SECONDS: i64 = 315_360_000;
const YEAR_BLOCKS: i32 = 262_800;
const TEN_YEAR_BLOCKS: i32 = 2_628_000;

/// Seconds per block at the 2-minute target — the "about `<date>`" estimate.
const SECONDS_PER_BLOCK: i64 = 120;

/// The line for a trigger that is only zeros (decision 2; P6-X76a: said
/// only when NO trigger is set — a 0 beside another value is "not this
/// one").
const MUST_BE_MORE_THAN_ZERO: &str = "Must be more than zero";

/// Parse one expander box as typed (P6-X76a): empty = `Ok(None)`, digits
/// = the value, `0` included. Signs (a negative value) and i32 overflow
/// are refused. The expander reads a 0 as "not this trigger" (a 0 in the
/// blocks box, or days, hours and minutes that add up to nothing), so
/// clearing a box by typing 0 is the same as emptying it.
pub fn parse_duration_part(text: &str) -> Result<Option<i32>, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(crate::i18n::tr("Digits only").into_owned());
    }
    // More than 10 digits cannot fit i32; the parse also catches the
    // 10-digit values above i32::MAX.
    let v: i64 = t
        .parse()
        .map_err(|_| crate::i18n::tr(messages::NUMBER_TOO_LARGE).into_owned())?;
    if v > i32::MAX as i64 {
        return Err(crate::i18n::tr(messages::NUMBER_TOO_LARGE).into_owned());
    }
    Ok(Some(v as i32))
}

/// Parse one trigger value on its own (blocks / days / hours / minutes):
/// [`parse_duration_part`] with `0` refused too — a lone zero sets no
/// trigger (decision 2). Empty means the trigger is unset (`Ok(None)`).
pub fn parse_duration_field(text: &str) -> Result<Option<i32>, String> {
    match parse_duration_part(text)? {
        Some(0) => Err(crate::i18n::tr(MUST_BE_MORE_THAN_ZERO).into_owned()),
        v => Ok(v),
    }
}

/// Total seconds for D days H hours M minutes (i64-checked; must fit i32).
/// All-zero inputs produce no duration.
pub fn dhd_to_seconds(days: i32, hours: i32, minutes: i32) -> Result<i64, String> {
    let s = i64::from(days) * 86_400 + i64::from(hours) * 3_600 + i64::from(minutes) * 60;
    if s <= 0 {
        return Err(crate::i18n::tr("Enter a duration").into_owned());
    }
    if s > i32::MAX as i64 {
        return Err(crate::i18n::tr("Duration is too large").into_owned());
    }
    Ok(s)
}

/// The smallest long-lock tier covering these triggers — the same rule as
/// rl-core's `send.rs` `long_lock_needed` (P4F-1): a trigger STRICTLY
/// greater than one year needs at least `OverOneYear`, strictly greater
/// than ten years `OverTenYears`. `None` = unset (treated as -1, which
/// never exceeds a threshold).
#[must_use]
pub fn long_lock_tier(blocks: Option<i32>, seconds: Option<i64>) -> LongLockOverride {
    let b = blocks.unwrap_or(-1);
    let s = seconds.unwrap_or(-1);
    if s > TEN_YEAR_SECONDS || b > TEN_YEAR_BLOCKS {
        return LongLockOverride::OverTenYears;
    }
    if s > YEAR_SECONDS || b > YEAR_BLOCKS {
        return LongLockOverride::OverOneYear;
    }
    LongLockOverride::None
}

/// Days-from-civil → (year, month, day) — Howard Hinnant's algorithm
/// (dependency-free calendar math).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    ((if m <= 2 { y + 1 } else { y }), m as u32, d as u32)
}

/// The "about `<date>`" estimate (decision 2): `now_secs + duration_secs`
/// formatted as `Dec 15, 2026` — the day in `zone` at that instant (P6-V30b;
/// P6-V30d/V44: the effective display zone, `format::display_zone`, in
/// production).
/// Pre-epoch totals clamp to 1970-01-01.
#[must_use]
pub fn about_date(now_secs: i64, duration_secs: i64, zone: &TimeZone) -> String {
    let total = now_secs.saturating_add(duration_secs);
    let days = if total < 0 {
        0
    } else {
        crate::vm::format::local_days(total, zone).max(0)
    };
    let (y, m, d) = civil_from_days(days);
    crate::vm::format::date_text(Some(y), m, d)
}

/// Human text for a D/H/M duration ("2 days", "4 hours 15 minutes").
#[must_use]
pub fn duration_text(days: Option<i32>, hours: Option<i32>, minutes: Option<i32>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(d) = days {
        parts.push(if d == 1 {
            crate::i18n::tr("1 day").into_owned()
        } else {
            crate::i18n::tr_args("{} days", &[&d.to_string()])
        });
    }
    if let Some(h) = hours {
        parts.push(if h == 1 {
            crate::i18n::tr("1 hour").into_owned()
        } else {
            crate::i18n::tr_args("{} hours", &[&h.to_string()])
        });
    }
    if let Some(m) = minutes {
        parts.push(if m == 1 {
            crate::i18n::tr("1 minute").into_owned()
        } else {
            crate::i18n::tr_args("{} minutes", &[&m.to_string()])
        });
    }
    parts.join(" ")
}

/// Split a seconds duration into (days, hours, minutes) for display.
#[must_use]
pub fn seconds_to_dhd(secs: i64) -> (i32, i32, i32) {
    let s = secs.max(0);
    let days = (s / 86_400).try_into().unwrap_or(i32::MAX);
    let hours = ((s % 86_400) / 3_600) as i32;
    let minutes = ((s % 3_600) / 60) as i32;
    (days, hours, minutes)
}

/// The decision-2 sentence: "Locked until N blocks / D days after the
/// transaction confirms (about `<date>` if confirmed now). Can't be spent
/// before." With BOTH triggers: "N blocks or D days after the transaction
/// confirms, whichever comes first" (P6-X76a: Core 458a069
/// `validateFutureCoin`, consensus/tx_verify.cpp:109-111, `canSpend =
/// isBlockMature || isTimeMature`) — the date estimate comes from the
/// EARLIER trigger. `""` when neither trigger is set.
#[must_use]
pub fn lock_line(
    blocks: Option<i32>,
    days: Option<i32>,
    hours: Option<i32>,
    minutes: Option<i32>,
    now_secs: i64,
    zone: &TimeZone,
) -> String {
    let block_text = blocks.map(|b| {
        if b == 1 {
            crate::i18n::tr("1 block").into_owned()
        } else {
            crate::i18n::tr_args("{} blocks", &[&b.to_string()])
        }
    });
    let time_secs = if days.is_none() && hours.is_none() && minutes.is_none() {
        None
    } else {
        dhd_to_seconds(days.unwrap_or(0), hours.unwrap_or(0), minutes.unwrap_or(0)).ok()
    };
    let time_text = time_secs
        .map(|_| duration_text(days, hours, minutes))
        .filter(|t| !t.is_empty());
    let both = blocks.is_some() && time_secs.is_some();
    let (when, est) = match (blocks.map(|b| i64::from(b) * SECONDS_PER_BLOCK), time_secs) {
        (Some(b), Some(t)) => (
            match (block_text, time_text.as_deref()) {
                (Some(b), Some(t)) => crate::i18n::tr_args("{} or {}", &[&b, t]),
                other => other
                    .0
                    .clone()
                    .or_else(|| other.1.map(|s| s.to_string()))
                    .unwrap_or_default(),
            },
            Some(b.min(t)),
        ),
        (Some(b), None) => (block_text.clone().unwrap_or_default(), Some(b)),
        (None, Some(t)) => (time_text.clone().unwrap_or_default(), Some(t)),
        (None, None) => return String::new(),
    };
    let about = est
        .map(|s| {
            crate::i18n::tr_args(
                " (about {} if confirmed now)",
                &[&about_date(now_secs, s, zone)],
            )
        })
        .unwrap_or_default();
    // P6-X76a: either trigger unlocks it — the line says so.
    let first = if both {
        crate::i18n::tr(", whichever comes first").into_owned()
    } else {
        String::new()
    };
    crate::i18n::tr_args(
        "Locked until {} after the transaction confirms{}{}. Can't be spent before.",
        &[&when, &first, &about],
    )
}

/// The [`FutureParams`] the expander builds: both triggers optional (Core
/// requires at least one — `FutureTriggerTooLong`'s sibling check), the
/// required tier, and `updatable_by_destination: false` (the v0 builder
/// hardcodes it — rl-core `send.rs`).
#[must_use]
pub fn future_params(
    blocks: Option<i32>,
    seconds: Option<i64>,
    tier: LongLockOverride,
) -> FutureParams {
    FutureParams {
        maturity: blocks,
        lock_time: seconds.and_then(|s| i32::try_from(s).ok()),
        long_lock: tier,
        updatable_by_destination: false,
    }
}

/// The user-facing message for a failed `Core::confirm` (closed lane: the
/// password itself never appears — PLAN §8).
#[must_use]
pub fn confirm_error_message(e: &CoreError) -> String {
    confirm_own_words(e).unwrap_or_else(|| {
        let raw = e.to_string();
        crate::i18n::tr_args("Send failed: {}", &[&crate::i18n::tr_dyn(&raw)])
    })
}

/// The send's own words for `e`, if it has any (else "Send failed: …").
#[must_use]
pub fn confirm_own_words(e: &CoreError) -> Option<String> {
    Some(match e {
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::UnknownDraft => {
            crate::i18n::tr("The draft expired — go back and send again").into_owned()
        }
        CoreError::FutureTriggerTooLong { needed } => match needed {
            LongLockOverride::OverOneYear => {
                crate::i18n::tr("Locked over a year — the \"I understand\" confirmation is missing")
                    .into_owned()
            }
            LongLockOverride::OverTenYears => crate::i18n::tr(
                "Locked over ten years — the \"I understand\" confirmations are missing",
            )
            .into_owned(),
            LongLockOverride::None => crate::i18n::tr("The future lock is too long").into_owned(),
        },
        CoreError::InsufficientFunds {
            required_sats,
            available_sats,
        } => crate::i18n::tr_args(
            "Not enough funds: the send needs {} RTM but only {} RTM is spendable",
            &[&rtm_display(*required_sats), &rtm_display(*available_sats)],
        ),
        // P6-X28 (the owner, 21:1x Q1 = A): `BroadcastRejected` means two
        // network peers on different subnets refused the send (rl-spv's
        // vote rule) and Core undid it, so the text says so and that
        // nothing was recorded — no "may still go through" (that line
        // belongs to the Unconfirmed warning). P6-V06 (finding 004): a
        // refusal for the fee says so in plain words; rl-spv sets the `fee`
        // flag only when every refusal carried the fee code 0x42 (P6-X83;
        // the Priority offer rides on it).
        CoreError::BroadcastRejected { fee: true, .. } => format!(
            "{}. {}",
            crate::i18n::tr(rl_core::broadcast::FEE_TOO_LOW),
            crate::i18n::tr(rl_core::broadcast::NOTHING_RECORDED)
        ),
        CoreError::BroadcastRejected { reason: d, .. } => format!(
            "{} ({d}). {}",
            crate::i18n::tr(rl_core::broadcast::REFUSED_BY_TWO_PEERS),
            crate::i18n::tr(rl_core::broadcast::NOTHING_RECORDED)
        ),
        CoreError::WalletLocked => {
            crate::i18n::tr("The wallet is locked — unlock it first").into_owned()
        }
        CoreError::NoWallet => {
            crate::i18n::tr("No wallet yet — create or restore one first").into_owned()
        }
        CoreError::NotStarted => {
            crate::i18n::tr("The wallet runtime is not available").into_owned()
        }
        // P6-V19b: the 5-minute window closed before the confirm (Core
        // checks it once, before signing): the box beside this line says
        // what opens it again — the code or the password.
        CoreError::SpendingWindowClosed => {
            crate::i18n::tr("The sending window closed.").into_owned()
        }
        // P6-V19b: the code box's answers, worded here per kind (the same
        // sentences Core uses), never built from the error itself.
        CoreError::SecondFactorRequired => {
            crate::i18n::tr("Enter the code from your authenticator app.").into_owned()
        }
        CoreError::SecondFactorWrong => {
            crate::i18n::tr("That code is not right. Try again.").into_owned()
        }
        CoreError::SecondFactorWait { seconds } => {
            let unit = if *seconds == 1 {
                crate::i18n::tr("second").into_owned()
            } else {
                crate::i18n::tr("seconds").into_owned()
            };
            crate::i18n::tr_args(
                "Wait {} {}, then enter a new code.",
                &[&seconds.to_string(), &unit],
            )
        }
        CoreError::ClockOff => crate::i18n::tr("Check this computer's date and time.").into_owned(),
        // P6-X53 (review C1): two peers refused the send but the record was
        // kept (rl-core's `RecordingBroadcaster`): Core's own two sentences,
        // as they are. No "Send failed:" in front: the payment may still go
        // through, and the toast stays until dismissed (`is_send_caveat`).
        CoreError::Other(m) if m.contains(rl_core::broadcast::MAY_STILL_GO_THROUGH) => {
            crate::i18n::tr_dyn(m)
        }
        CoreError::Other(m) if m.starts_with(NOTHING_TO_SEND_PREFIX) => {
            crate::i18n::tr(NOTHING_TO_SEND).into_owned()
        }
        // P6-X88: Core's own sentence ("Not enough funds: this send needs
        // the locked smartnode collateral. …"), worded in messages.rs.
        CoreError::CollateralLocked { .. } => {
            crate::i18n::tr(messages::COLLATERAL_LOCKED).into_owned()
        }
        // P6-X77-f1 (X77 review C5): Core's own sentence, word for word —
        // worded in messages.rs (`FIRST_SCAN_PENDING`) and pinned to Core's
        // Display by the send.rs test, so the GUI can never drift from the
        // words Core prints. The send is refused while the wallet's saved
        // first-scan-pending flag is set (restore/import until the runtime
        // settles the first scan).
        CoreError::FirstScanPending => crate::i18n::tr(messages::FIRST_SCAN_PENDING).into_owned(),
        // P6-R13 F1: a broadcast failure is an `Io` too, but no file problem.
        CoreError::Io(m) if m.starts_with(rl_core::broadcast::NETWORK_NOT_REACHED) => {
            crate::i18n::tr(messages::NOT_SENT_OFFLINE).into_owned()
        }
        CoreError::Io(m) if m.starts_with(rl_core::broadcast::BROADCAST_FAILED) => return None,
        // P6-X126: a file I/O failure (a wallet file could not be read or
        // saved) gets the plain folder words, not the raw error.
        CoreError::Io(_) => crate::i18n::tr(messages::FILE_PROBLEM).into_owned(),
        _ => return None,
    })
}

/// P6-V19b: a confirm refusal the user answers on the sheet itself — a
/// wrong password, the window closed, a code wanted, wrong, too early or
/// against a wrong clock. The sheet stays open with its draft and the box;
/// every other failure closes it with a toast (P5-FX-010).
#[must_use]
pub fn keeps_sheet_open(e: &CoreError) -> bool {
    matches!(
        e,
        CoreError::WrongPassword
            | CoreError::SpendingWindowClosed
            | CoreError::SecondFactorRequired
            | CoreError::SecondFactorWrong
            | CoreError::SecondFactorWait { .. }
            | CoreError::ClockOff
    )
}

/// What a draft output row IS on the review sheet (P5-FX-008). The kind
/// comes from the draft itself — `change_index` / `asset_change_index`
/// mark the change outputs, `is_ours` (without being change) marks a
/// payment to one of the wallet's own addresses. It is NEVER inferred
/// from the output's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// A payment to a foreign address.
    Recipient,
    /// The change output — back to the wallet (the RTM change, or the
    /// asset change of an asset draft; both render the same).
    Change,
    /// A payment to one of the wallet's own addresses (not change).
    OwnWallet,
}

impl OutputKind {
    /// The screen's row-style key (the Slint row switches on it).
    #[must_use]
    pub const fn style(self) -> &'static str {
        match self {
            Self::Recipient => "recipient",
            Self::Change => "change",
            Self::OwnWallet => "own",
        }
    }

    /// The row's label text — the recipient row's primary text stays its
    /// address (empty here); the other two are labelled so a swapped
    /// address reads at a glance.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recipient => "",
            Self::Change => "Change — back to your wallet",
            Self::OwnWallet => "To your own wallet",
        }
    }
}

/// One output row of the draft (display strings — the VM formats, the
/// screen renders).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRow {
    /// The address in the chain's string form (decoded, or "(unknown)").
    pub address: String,
    /// The amount (`format_rtm` for RTM outputs; the asset amount in its
    /// decimals, or the unique range, for asset outputs — P5-A4-1b).
    pub amount: String,
    /// The amount's unit ("" when the amount already carries it — the
    /// named unique run "PFP #5–#9 (5 NFTs)"; "RTM"; the asset name, or
    /// "NFT" for a unique run without display context — P5-A4-1b).
    pub unit: String,
    /// Whether the payee/script belongs to this wallet (the change row
    /// and a payment to our own address).
    pub is_ours: bool,
    /// What the row is (P5-FX-008) — drives the row's label and styling.
    pub kind: OutputKind,
}

/// The parsed expander state ("" fields are unset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DurationValues {
    /// "Unlock after N blocks" ("" = unset).
    pub blocks: Option<i32>,
    /// "Unlock after D days …" ("" = unset).
    pub days: Option<i32>,
    /// "… H hours" ("" = unset).
    pub hours: Option<i32>,
    /// "… M minutes" ("" = unset).
    pub minutes: Option<i32>,
    /// The time trigger as total seconds (unset parts count as zero).
    pub seconds: Option<i64>,
    /// The smallest tier these triggers need (P4F-1 thresholds).
    pub tier: LongLockOverride,
}

impl DurationValues {
    /// At least one trigger is set.
    #[must_use]
    pub fn has_trigger(&self) -> bool {
        self.blocks.is_some() || self.seconds.is_some()
    }
}

/// The review sheet (P5-A3-2): what Core drafted (decision 1), the
/// "Make this a Future" expander (decision 2) and the confirm outcome
/// (decisions 3 + 4).
///
/// Like [`SendVm`] this is a PURE state machine — the `Core` calls
/// (`draft_send` with the future params, `confirm`) are issued through a
/// [`ReviewDoor`] by the caller (`wire_review` / the app bootstrap); the
/// VM owns the draft content, the duration validation, the long-lock ack
/// tiers and the confirm outcome, so every rule is unit-testable node-less.
///
/// The password DATA lives in the `SendReview` Slint global (the field
/// two-way binds it, the lock screen's pattern — `vm/lock.rs`); the wiring
/// builds a [`SecretString`] from it at the confirm call (closed lane: it
/// never appears in an error, log or snapshot; on a wrong password the
/// wiring clears the field and the sheet stays open — decision 3).
#[derive(Debug)]
pub struct ReviewVm {
    /// The request the current draft was built from (the base for the
    /// future rebuild). `None` while the sheet was opened before a Next
    /// draft (the bootstrap [`Self::pending`] shape) — `start_review`
    /// records the form's request when the draft fires.
    request: Option<SendRequest>,
    /// The ASSET send this sheet reviews (P5-A4-1b, decision 2): the request
    /// (the `AssetSendRequest` the draft was built from) plus the verified
    /// display context — the asset's name + decimals — the output rows' unit
    /// is rendered from. `None` = a plain / future send.
    asset_request: Option<AssetSendRequest>,
    /// The display context for [`Self::asset_request`] (name, decimals).
    asset_display: Option<(String, u8)>,
    /// P6-AS10: the asset issue (a mint) this sheet reviews: its title, rows
    /// and button replace the send's. Set by the press
    /// ([`Self::begin_issue`]), filled when the draft lands
    /// ([`Self::set_issue`]). It is an asset sheet ([`Self::is_asset`]) with
    /// no `asset_request`.
    issue: Option<IssueSheet>,
    /// P6-AS10: the last confirm that went out was an issue's, this draft.
    /// Kept through [`Self::cancel`]: the result of a sheet left while its
    /// Confirm ran still gets the issue's words ([`Self::refusal_message`]).
    /// P6-AS9b: with its kind (a create has its own words).
    issue_confirm: Option<(DraftId, IssueKind)>,
    /// P6-V06-F1: the sheet reviews a "Send again at Priority" re-draft —
    /// Core's draft over EXACTLY the refused send's coins. It stays a
    /// same-coins plain send: "Make this a Future" hides (a future rebuild
    /// is a fresh `draft_send` with a free coin selection, which could pay
    /// the recipient twice if the refused send still goes through). Set by
    /// [`start_priority_review`]; cleared by [`Self::set_request`] (Next)
    /// and [`Self::cancel`].
    same_coins: bool,
    /// The chain (address display form for the draft's outputs).
    params: Params,
    /// What Core drafted (`None` = the sheet is closed / cancelled).
    draft: Option<Draft>,
    /// The future params of the CURRENT draft (`Some` = it is a future).
    future: Option<FutureParams>,
    /// Pending future params for a rebuild that hasn't landed yet.
    pending_future: Option<FutureParams>,
    // ── "Make this a Future" expander (decision 2: durations only) ──
    /// The expander is open.
    future_open: bool,
    /// P6-X76a: the sheet was opened from "Send a future"
    /// ([`Self::want_future`]): while "Make this a Future" is on, Confirm
    /// waits for built terms — there is no plain send to confirm then.
    /// Turned off, the switch still makes it a plain send. Cleared with the
    /// expander (a new plain draft, Cancel).
    future_wanted: bool,
    /// Raw field texts ("" = trigger unset).
    blocks: String,
    days: String,
    hours: String,
    minutes: String,
    /// The error line under the expander ("" = none).
    future_error: String,
    /// The "I understand" acks (over one year / over ten years).
    ack_one_year: bool,
    ack_ten_years: bool,
    /// A future rebuild `draft_send` is in flight (Build stays busy).
    building: bool,
    /// P6-X31 (fix-check a2, Fable F1): the rebuild the sheet waits for, by
    /// ticket. [`Self::begin_future_build`] takes a new one; a Cancel (also
    /// Escape, Home or a lock: they cancel through the same path), a new
    /// request and any landed draft move it on, so a result for an older
    /// ticket finds [`Self::awaits_build`] false and is dropped.
    build_ticket: u64,
    /// P6-V01 (Fable 001/006/008): the next [`sync_review`] writes the
    /// expander texts into the fields and clears the password box. Set
    /// only where the VM means to replace what the boxes show (a new draft
    /// landed, the sheet was cancelled); every other sync leaves the boxes
    /// to the user — they report each edit, so the VM already holds what
    /// they show.
    push_fields: bool,
    // ── Confirm (decision 3) ──
    /// A `Core::confirm` is in flight (decision 4: the button is busy —
    /// double-submit impossible).
    confirming: bool,
    /// The error line under the password field ("" = none).
    confirm_error: String,
    /// The confirmed txid (the success line shows it in display form).
    txid: Option<Txid>,
    /// P6-V19b: what Confirm needs — the row (window open or the switch
    /// off), the code box or the password box. Set by the app VM from
    /// Core's lock status only ([`crate::vm::spend_window`]); the default
    /// is the password box (no status read: the legacy confirm).
    auth: SheetAuth,
    /// P6-V19b: two-step unlock is on (Core's last status), so a window
    /// refusal brings the code box back, not the password box.
    second_factor: bool,
    /// The wall clock for the "about `<date>`" estimate: `None` in
    /// production — the line reads the clock WHEN IT IS COMPUTED
    /// ([`Self::lock_line_text`], P5-FX-009: an estimate frozen at app
    /// start goes stale) — or a fixed value pinned by tests with
    /// [`Self::set_now`].
    now_secs: Option<i64>,
}

impl ReviewVm {
    /// A fresh sheet for `request` (the form's `build_request` result) on
    /// `chain`.
    #[must_use]
    pub fn new(request: SendRequest, chain: Chain) -> Self {
        Self::from_parts(Some(request), chain)
    }

    /// A fresh sheet with no base request yet (the app bootstrap — the
    /// request is unknown until the first Next; `start_review` records the
    /// form's request through [`Self::set_request`] when the draft fires).
    #[must_use]
    pub fn pending(chain: Chain) -> Self {
        Self::from_parts(None, chain)
    }

    /// The shared constructor body.
    fn from_parts(request: Option<SendRequest>, chain: Chain) -> Self {
        Self {
            request,
            asset_request: None,
            asset_display: None,
            issue: None,
            issue_confirm: None,
            same_coins: false,
            params: match chain {
                Chain::Mainnet => Params::MAINNET,
                Chain::Regtest => Params::REGTEST,
            },
            draft: None,
            future: None,
            pending_future: None,
            future_open: false,
            future_wanted: false,
            blocks: String::new(),
            days: String::new(),
            hours: String::new(),
            minutes: String::new(),
            future_error: String::new(),
            ack_one_year: false,
            ack_ten_years: false,
            building: false,
            build_ticket: 0,
            push_fields: false,
            auth: SheetAuth::Password,
            second_factor: false,
            confirming: false,
            confirm_error: String::new(),
            txid: None,
            now_secs: None, // production: read the clock when the line is computed
        }
    }

    /// Record the base request for a future rebuild (the form's
    /// `build_request` result — `start_review` does this when the draft
    /// fires). This is the PLAIN flow's sheet entry: it clears the asset
    /// context so the two flows never mix on one sheet visit (P5-A4-1b —
    /// an asset send can't rebuild into a future).
    pub fn set_request(&mut self, request: SendRequest) {
        self.request = Some(request);
        self.asset_request = None;
        self.asset_display = None;
        self.issue = None;
        self.same_coins = false;
        self.forget_build(); // P6-X31: a new sheet visit waits for no old rebuild
    }

    /// P6-V06-F1: mark this sheet as the "Send again at Priority" re-draft
    /// (call after [`Self::set_request`], which clears the mark): the
    /// future expander hides and [`Self::begin_future_build`] refuses.
    pub fn set_same_coins_redraft(&mut self) {
        self.same_coins = true;
    }

    /// P6-V06-F1: the sheet reviews a same-coins Priority re-draft (no
    /// "Make this a Future" on it).
    #[must_use]
    pub fn is_same_coins_redraft(&self) -> bool {
        self.same_coins
    }

    /// Pin the wall clock (tests; production reads the clock when the
    /// "about `<date>`" line is computed).
    pub fn set_now(&mut self, secs: i64) {
        self.now_secs = Some(secs);
    }

    /// The wall-clock unix seconds at THIS moment (the "about `<date>`"
    /// estimate reads the clock when the lock line is computed — P5-FX-009).
    fn clock_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    // ── sheet state ──

    /// The sheet is open (a draft exists).
    #[must_use]
    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
    }

    /// The current draft is a future (its params went with it).
    #[must_use]
    pub fn is_future(&self) -> bool {
        self.future.is_some()
    }

    /// The draft's opaque id (for `Core::confirm`), when open.
    #[must_use]
    pub fn draft_id(&self) -> Option<DraftId> {
        self.draft.as_ref().map(|d| d.id)
    }

    /// The request behind the current draft (the base for the rebuild),
    /// when one is recorded (`None` = the bootstrap sheet before a Next).
    #[must_use]
    pub fn request(&self) -> Option<&SendRequest> {
        self.request.as_ref()
    }

    /// Record the ASSET send this sheet reviews (P5-A4-1b): the request plus
    /// the verified display context (the asset's name + decimals — the
    /// output rows' unit). This is the ASSET flow's sheet entry: it clears
    /// the plain request so the two flows never mix on one sheet visit (an
    /// asset send has no future-rebuild base; the expander is hidden while
    /// it is reviewed).
    pub fn set_asset_request(&mut self, request: AssetSendRequest, name: String, decimals: u8) {
        self.asset_request = Some(request);
        self.asset_display = Some((name, decimals));
        self.request = None;
        self.issue = None;
        self.same_coins = false;
        self.forget_build(); // P6-X31: as `set_request`
    }

    /// P6-AS10: a Mint press — the sheet waits for this asset's draft. The
    /// ISSUE flow's sheet entry, as [`Self::set_asset_request`] is the asset
    /// send's: no other request stays.
    pub fn begin_issue(&mut self, asset_id: &str) {
        self.issue = Some(IssueSheet::pressed(asset_id));
        self.asset_request = None;
        self.asset_display = None;
        self.request = None;
        self.same_coins = false;
        self.forget_build(); // P6-X31: as `set_request`
    }

    /// P6-AS10: the issue's draft landed — what the sheet shows for it (call
    /// before [`Self::set_draft`]).
    pub fn set_issue(&mut self, sheet: IssueSheet) {
        self.issue = Some(sheet);
    }

    /// P6-AS10: the issue's draft was refused: its context goes, unless the
    /// sheet has moved on to something else.
    pub fn drop_issue(&mut self, asset_id: &str) {
        if self.issue_asset_id() == Some(asset_id) {
            self.issue = None;
        }
    }

    /// The asset the sheet's issue is for (`None` = not an issue).
    #[must_use]
    pub fn issue_asset_id(&self) -> Option<&str> {
        self.issue.as_ref().map(|i| i.asset_id.as_str())
    }

    /// The issue the sheet shows (empty before its draft landed).
    #[must_use]
    pub fn issue(&self) -> Option<&IssueSheet> {
        self.issue.as_ref()
    }

    /// The words for draft `id`'s refused confirm (P6-AS10): an issue's are
    /// Core's own sentences, everything else is [`confirm_error_message`].
    #[must_use]
    pub fn refusal_message(&self, id: DraftId, e: &CoreError) -> String {
        match &self.issue_confirm {
            Some((sent, IssueKind::Mint)) if *sent == id => mint_error_message(e),
            Some((sent, IssueKind::Create { .. })) if *sent == id => create_error_message(e),
            _ => confirm_error_message(e),
        }
    }

    /// P6-AS9b: draft `id`'s confirm was a create's — the name it creates.
    #[must_use]
    pub fn confirmed_create(&self, id: DraftId) -> Option<&str> {
        match &self.issue_confirm {
            Some((sent, IssueKind::Create { name })) if *sent == id => Some(name),
            _ => None,
        }
    }

    /// P6-AS9b (A4 review C4): draft `id`'s confirm was an issue's — a mint
    /// or a create never offers "Send again at Priority".
    fn confirmed_issue(&self, id: DraftId) -> bool {
        matches!(&self.issue_confirm, Some((sent, _)) if *sent == id)
    }

    /// The asset request the sheet reviews, when this is an asset send.
    #[must_use]
    pub fn asset_request(&self) -> Option<&AssetSendRequest> {
        self.asset_request.as_ref()
    }

    /// The sheet reviews an ASSET send (P5-A4-1b): the screen hides the
    /// "Make this a Future" expander then — an asset spend can't be wrapped
    /// in a future (the `draft_send` rebuild path is RTM-only). P6-AS10: or
    /// an asset issue (a mint), which opens over the asset page too.
    #[must_use]
    pub fn is_asset(&self) -> bool {
        self.asset_request.is_some() || self.issue.is_some()
    }

    /// The chain the wallet runs on.
    #[must_use]
    pub fn chain(&self) -> Chain {
        if self.params == Params::MAINNET {
            Chain::Mainnet
        } else {
            Chain::Regtest
        }
    }

    // ── draft content (decision 1: exactly what Core drafted) ──

    /// The outputs as rows — in the draft's order (destination first, then
    /// change). Nothing is recomputed: the amounts are the draft's own
    /// numbers. Asset outputs (P5-A4-1b) carry the asset's unit: a
    /// fungible amount in the asset's decimals, or the unique run named by
    /// the asset ("PFP #5–#9 (5 NFTs)"). The kind is the draft's own
    /// (P5-FX-008): `change_index` / `asset_change_index` → [`OutputKind::Change`],
    /// an `is_ours` output that is not change → [`OutputKind::OwnWallet`],
    /// the rest are recipients — never inferred from position.
    #[must_use]
    pub fn outputs(&self) -> Vec<OutputRow> {
        let Some(d) = &self.draft else {
            return Vec::new();
        };
        d.outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let address = o
                    .address
                    .as_ref()
                    .map(|a| a.display(&self.params))
                    .unwrap_or_else(|| crate::i18n::tr("(unknown)").into_owned());
                let (amount, unit) = match o.asset.as_ref() {
                    Some(t) => self.format_asset_amount(t),
                    None => (rtm_display(o.value_sats.unwrap_or(0)), "RTM".to_owned()),
                };
                let kind = if d.change_index == Some(i) || d.asset_change_index == Some(i) {
                    OutputKind::Change
                } else if o.is_ours {
                    OutputKind::OwnWallet
                } else {
                    OutputKind::Recipient
                };
                OutputRow {
                    address,
                    amount,
                    unit,
                    is_ours: o.is_ours,
                    kind,
                }
            })
            .collect()
    }

    /// Format one asset output (P5-A4-1b): a UNIQUE run (the `unique_id` is
    /// set) as the asset's name with the run — `PFP #5–#9 (5 NFTs)`
    /// (P5-FX-008: the row NAMES the asset; `N * ASSET_UNIT` base units
    /// decode to the `N` ids of the run) — or, without display context
    /// (unreachable in the app flow — the sheet opens with context from
    /// [`Self::set_asset_request`]), the bare run with the `NFT` unit; a
    /// FUNGIBLE amount in the asset's decimals with the asset's name as
    /// unit. Without display context the raw base units stand in.
    fn format_asset_amount(&self, t: &rl_core::AssetTransfer) -> (String, String) {
        if t.is_unique {
            let count = ((t.amount / crate::vm::assets::ASSET_UNIT).max(1)) as u64;
            let start = t.unique_id.unwrap_or(0);
            let run = if count <= 1 {
                format!("#{start}")
            } else {
                format!("#{}–#{}", start, start + count - 1)
            };
            return match &self.asset_display {
                // Named: the asset first — "PFP #5–#9 (5 NFTs)" (the unit
                // stays empty; the row renders the amount verbatim).
                Some((name, _)) => (
                    if count <= 1 {
                        format!("{name} {run}")
                    } else {
                        crate::i18n::tr_args("{} {} ({} NFTs)", &[name, &run, &count.to_string()])
                    },
                    String::new(),
                ),
                None => (run, "NFT".to_owned()),
            };
        }
        match &self.asset_display {
            Some((name, decimals)) => (
                crate::vm::assets::decimal_amount(t.amount, *decimals),
                name.clone(),
            ),
            None => (t.amount.to_string(), "base units".to_owned()),
        }
    }
    /// The miner fee in RTM ("" = no draft).
    #[must_use]
    pub fn miner_fee_text(&self) -> String {
        self.draft
            .as_ref()
            .map(|d| rtm_display(d.miner_fee_sats))
            .unwrap_or_default()
    }

    /// P6-X68 (screenshot review): the note under the miner-fee row when
    /// the draft's fee rate is NOT the wallet default — the form's preset
    /// chip was switched (Minimum sends `None`, the wallet default applies),
    /// so the sheet says which rate the user chose: "Priority · 2 sat/vB"
    /// or "Custom · N sat/vB" (the form caption's style, minus the
    /// "(wallet default)" tag). "" while the draft used the wallet default
    /// (or no request is recorded) — the row then stands alone.
    #[must_use]
    pub fn fee_note_text(&self) -> String {
        let Some(rate) = self.request.as_ref().and_then(|r| r.fee_rate_sats_per_vb) else {
            return String::new();
        };
        let is_priority = rate == rl_core::api::FEE_PRESETS_SAT_PER_VB[1];
        let rate = rate.to_string();
        if is_priority {
            crate::i18n::tr_args("Priority · {} sat/vB", &[&rate])
        } else {
            crate::i18n::tr_args("Custom · {} sat/vB", &[&rate])
        }
    }

    /// The special (future) fee in RTM — `None` when the draft carries
    /// none (the row stays hidden).
    #[must_use]
    pub fn special_fee_text(&self) -> Option<String> {
        self.draft
            .as_ref()
            .and_then(|d| d.special_fee_sats.map(rtm_display))
    }

    /// The total LEAVING the wallet (P5-FX-008): the sum of the outputs
    /// that are NOT the wallet's own + miner fee + the special fee when
    /// present. Change and payments to our own addresses stay in the
    /// wallet — they don't leave — so they are out of the total; for a
    /// send to self it is just the fees. Display math over the draft's own
    /// numbers — no coin selection, no fee sizing.
    #[must_use]
    pub fn total_text(&self) -> String {
        let Some(d) = &self.draft else {
            return String::new();
        };
        let out: u64 = d
            .outputs
            .iter()
            .filter(|o| !o.is_ours)
            .map(|o| o.value_sats.unwrap_or(0))
            .sum();
        let total = out
            .saturating_add(d.miner_fee_sats)
            .saturating_add(d.special_fee_sats.unwrap_or(0));
        rtm_display(total)
    }

    /// Every `Draft.warnings` line, verbatim (Core decides the wording) —
    /// except, for a Fee included draft, Core's `fee included: total …`
    /// line (P6-M4b): the sheet shows the same three numbers as its own
    /// rows (P6-M4c), in RTM; and, for a future with no special fee (the
    /// draft's `special_fee_sats` is 0 or absent), Core's `this future costs
    /// 0 RTM …` line (P6-X59, rc.1 polish item 5: nothing to warn about);
    /// and, for a mint or a create, Core's `minting costs …` / `creating this
    /// asset costs …` line (P6-AS10, P6-AS9b: the sheet shows the fee as its
    /// own row); and what a Send all leaves behind is said once per kind
    /// (`left_in_wallet`).
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let Some(d) = &self.draft else {
            return Vec::new();
        };
        let fee_included = self.fee_included();
        let no_special_fee = d.special_fee_sats.unwrap_or(0) == 0;
        let mut out: Vec<String> = Vec::new();
        for w in d
            .warnings
            .iter()
            .filter(|w| !(fee_included && w.starts_with(FEE_INCLUDED_WARNING_PREFIX)))
            .filter(|w| !(no_special_fee && w.starts_with(FUTURE_FEE_WARNING_PREFIX)))
            .filter(|w| {
                !(self.issue.is_some()
                    && (w.starts_with(MINT_FEE_WARNING_PREFIX)
                        || w.starts_with(CREATE_FEE_WARNING_PREFIX)))
            })
        {
            match left_in_wallet(w) {
                Some(line) if out.iter().any(|o| o == line) => {}
                Some(line) => out.push(line.to_owned()),
                None => out.push(w.clone()),
            }
        }
        out
    }

    /// P6-M4c: the draft was built with Fee included (the recorded
    /// request's amount is `SendAmount::FeeIncluded`): the sheet shows
    /// "Recipient gets", "Fee" and "Total sent", and the future
    /// expander hides (Core refuses a future wrapper on a fee-included
    /// total — the special fee would sit on top of it).
    #[must_use]
    pub fn fee_included(&self) -> bool {
        matches!(
            self.request.as_ref().map(|r| r.amount),
            Some(SendAmount::FeeIncluded(_))
        )
    }

    /// P6-M4c: what the recipient gets — the draft's payment output (Core
    /// puts it first; the fee already came out of it) in RTM ("" = no
    /// draft).
    #[must_use]
    pub fn recipient_gets_text(&self) -> String {
        self.draft
            .as_ref()
            .and_then(|d| d.outputs.first())
            .and_then(|o| o.value_sats)
            .map(rtm_display)
            .unwrap_or_default()
    }

    /// A `draft_send` result landed (plain on Next, future on rebuild).
    /// Replaces the draft, resets the confirm state and folds in any
    /// pending future params (the rebuild we fired).
    pub fn set_draft(&mut self, draft: Draft) {
        self.draft = Some(draft);
        if let Some(p) = self.pending_future.take() {
            self.future = Some(p);
            self.fill_expander_from(&p);
            self.future_open = true;
        } else {
            self.future = None;
            self.reset_expander();
        }
        self.building = false;
        // P6-X31: no rebuild started before this draft may land on it.
        self.build_ticket = self.build_ticket.wrapping_add(1);
        self.confirming = false;
        self.confirm_error.clear();
        self.txid = None;
        // P6-V01: a new draft is a new review — the fields show its
        // expander state and the password box starts empty (a password
        // typed for the last sheet and abandoned never waits in the box).
        self.push_fields = true;
    }

    // ── "Make this a Future" (decision 2) ──

    /// Open/close the expander (the sheet's "Make this a Future" toggle).
    pub fn set_future_open(&mut self, open: bool) {
        self.future_open = open;
        if open {
            // P6-X31-R (C3): text left in the fields is judged again, so
            // the line that says why Confirm and Build are off comes back.
            self.revalidate_future();
        } else {
            self.future_error.clear();
        }
    }

    /// The expander is open.
    #[must_use]
    pub fn future_open(&self) -> bool {
        self.future_open
    }

    /// P6-X76a (the owner's rc.1 notes): the form sends a future ("Send a
    /// future" on the Futures page), so its plain draft opens with "Make
    /// this a Future" already on and Confirm waiting for the terms
    /// ([`Self::terms_unbuilt`]). Call after [`Self::set_draft`] (a plain
    /// draft resets the expander). Nothing on a sheet that hides the
    /// switch (an asset send, a Fee included total, a same-coins re-draft).
    pub fn want_future(&mut self) {
        if self.is_asset() || self.same_coins || self.fee_included() {
            return;
        }
        self.future_wanted = true;
        self.future_open = true;
        self.revalidate_future();
    }

    /// Set the "Unlock after N blocks" field and revalidate.
    pub fn set_blocks(&mut self, text: &str) {
        self.blocks = text.to_owned();
        self.revalidate_future();
    }

    /// Set the "D days" field and revalidate.
    pub fn set_days(&mut self, text: &str) {
        self.days = text.to_owned();
        self.revalidate_future();
    }

    /// Set the "H hours" field and revalidate.
    pub fn set_hours(&mut self, text: &str) {
        self.hours = text.to_owned();
        self.revalidate_future();
    }

    /// Set the "M minutes" field and revalidate.
    pub fn set_minutes(&mut self, text: &str) {
        self.minutes = text.to_owned();
        self.revalidate_future();
    }

    /// The parsed expander state (invalid fields parse to `None`).
    #[must_use]
    pub fn duration_values(&self) -> DurationValues {
        self.parse_expander()
    }

    /// The raw "Unlock after N blocks" field text ("" = unset).
    #[must_use]
    pub fn blocks_text(&self) -> &str {
        &self.blocks
    }

    /// The raw "D days" field text ("" = unset).
    #[must_use]
    pub fn days_text(&self) -> &str {
        &self.days
    }

    /// The raw "H hours" field text ("" = unset).
    #[must_use]
    pub fn hours_text(&self) -> &str {
        &self.hours
    }

    /// The raw "M minutes" field text ("" = unset).
    #[must_use]
    pub fn minutes_text(&self) -> &str {
        &self.minutes
    }

    /// The error line under the expander ("" = none).
    #[must_use]
    pub fn future_error(&self) -> &str {
        &self.future_error
    }

    /// The smallest tier the current triggers need (which acks show).
    #[must_use]
    pub fn required_tier(&self) -> LongLockOverride {
        self.parse_expander().tier
    }

    /// The "I understand" (over one year) is checked.
    #[must_use]
    pub fn ack_one_year(&self) -> bool {
        self.ack_one_year
    }

    /// The "I understand" (over ten years) is checked.
    #[must_use]
    pub fn ack_ten_years(&self) -> bool {
        self.ack_ten_years
    }

    /// Check/uncheck the one-year ack and revalidate.
    pub fn set_ack_one_year(&mut self, on: bool) {
        self.ack_one_year = on;
        self.revalidate_future();
    }

    /// Check/uncheck the ten-year ack and revalidate.
    pub fn set_ack_ten_years(&mut self, on: bool) {
        self.ack_ten_years = on;
        self.revalidate_future();
    }

    /// The expander is ready: a trigger set, no field error and every
    /// needed ack given.
    #[must_use]
    pub fn future_ready(&self) -> bool {
        self.future_error.is_empty() && self.parse_expander().has_trigger()
    }

    /// A future rebuild `draft_send` is in flight (Build stays busy).
    #[must_use]
    pub fn building(&self) -> bool {
        self.building
    }

    /// P6-X53 (fix-check T6a, a5 Fable F1): what the lock line adds while
    /// the held draft is a future and "Make this a Future" is off — why
    /// Confirm is off ([`Self::terms_unbuilt`]) and how to go on. Owner's
    /// OK 11-26 17:3x; one const so a wording change is one line.
    pub const FUTURE_SWITCH_OFF_NOTE: &'static str = "This draft is still a Future. Turn the \
        switch back on to send it, or Cancel and press Next for a plain send.";

    /// The decision-2 sentence for the CURRENT state: the draft's future
    /// params when the draft is a future, else the expander's values (while
    /// open). `""` when neither applies.
    ///
    /// P5-FX-009: the "about `<date>`" estimate reads the wall clock HERE
    /// (when the line is computed), not at app start — an estimate frozen
    /// at startup goes stale while the sheet stays open.
    ///
    /// P6-X53: a future draft under the switch turned off keeps its own
    /// terms on the line (they are what Confirm would sign) and gets
    /// [`Self::FUTURE_SWITCH_OFF_NOTE`] appended.
    #[must_use]
    pub fn lock_line_text(&self) -> String {
        // The pinned test clock wins and reads in UTC (the same text on
        // every machine); production reads the clock now, in the local
        // zone (P6-V30b; P6-V44: the effective display zone).
        let (now_secs, zone) = match self.now_secs {
            Some(t) => (t, TimeZone::UTC),
            None => (Self::clock_now(), crate::vm::format::display_zone()),
        };
        let zone = &zone;
        if let Some(p) = &self.future {
            let (d, h, m) = match p.lock_time.filter(|&s| s > 0) {
                Some(s) => {
                    let (dd, hh, mm) = seconds_to_dhd(i64::from(s));
                    (
                        (dd > 0).then_some(dd),
                        (hh > 0).then_some(hh),
                        (mm > 0).then_some(mm),
                    )
                }
                None => (None, None, None),
            };
            let line = lock_line(p.maturity, d, h, m, now_secs, zone);
            if self.future_open {
                return line;
            }
            if line.is_empty() {
                return crate::i18n::tr(Self::FUTURE_SWITCH_OFF_NOTE).into_owned();
            }
            return format!("{line} {}", crate::i18n::tr(Self::FUTURE_SWITCH_OFF_NOTE));
        }
        if !self.future_open {
            return String::new();
        }
        let v = self.parse_expander();
        if !v.has_trigger() {
            return String::new();
        }
        lock_line(v.blocks, v.days, v.hours, v.minutes, now_secs, zone)
    }

    /// Fire the future rebuild: returns the [`FutureParams`] the caller
    /// sends with `Core::draft_send` (via [`Self::request_with_future`]);
    /// the result lands through [`Self::set_draft`]. `None` = not ready —
    /// the error line says why.
    pub fn begin_future_build(&mut self) -> Option<FutureParams> {
        if !self.can_build() {
            return None;
        }
        let p = self.build_future()?;
        self.building = true;
        self.build_ticket = self.build_ticket.wrapping_add(1);
        self.pending_future = Some(p);
        Some(p)
    }

    /// "Build future send" may start a rebuild: the terms are ready, and
    /// the rule below holds. One rule for the button, Enter
    /// ([`sync_review`]'s `future-ready`) and [`Self::begin_future_build`]
    /// (P6-X31, fix-check a2 GPT F5: the button used to ignore the txid).
    ///
    /// - P6-V06-F1: a same-coins re-draft never becomes a fresh, freely
    ///   selected draft (a belt under the hidden expander).
    /// - P6-X21-R: no rebuild while a confirm is out, or after it sent. A
    ///   rebuilt draft lands as a fresh sheet beside the send Core still
    ///   holds, and its Confirm would pay a second time from other coins.
    #[must_use]
    pub fn can_build(&self) -> bool {
        !self.same_coins && !self.confirming && self.txid.is_none() && self.future_ready()
    }

    /// P6-X31: the ticket of the rebuild just started (read right after
    /// [`Self::begin_future_request`]; its result carries it back).
    #[must_use]
    pub fn build_ticket(&self) -> u64 {
        self.build_ticket
    }

    /// P6-X31 (fix-check a2: Fable F1, GPT F2): the sheet still waits for
    /// the rebuild that took `ticket`. False once the user left the sheet
    /// (Cancel, Escape, Home, a lock), a new request was recorded or any
    /// draft landed: that result is stale and must not touch the sheet.
    #[must_use]
    pub fn awaits_build(&self, ticket: u64) -> bool {
        self.building && self.build_ticket == ticket
    }

    /// P6-X31: no rebuild in flight is waited for any more.
    fn forget_build(&mut self) {
        self.building = false;
        self.pending_future = None;
        self.build_ticket = self.build_ticket.wrapping_add(1);
    }

    /// The request rebuilt with `params` (the future wrapper added).
    /// `None` while no base request is recorded — unreachable in the app
    /// flow (the sheet opens only after a Next draft, which records it).
    #[must_use]
    pub fn request_with_future(&self, params: FutureParams) -> Option<SendRequest> {
        let mut r = self.request.clone()?;
        r.future = Some(params);
        Some(r)
    }

    /// P6-X21-R (delta wave 4, a1 Gemini F5): start the future rebuild and
    /// hand back its request. A sheet with no base request (an asset sheet;
    /// the screen hides the expander there) starts nothing: `building`
    /// would stick, with no result on its way to clear it.
    pub fn begin_future_request(&mut self) -> Option<SendRequest> {
        self.request.as_ref()?;
        let p = self.begin_future_build()?;
        self.request_with_future(p)
    }

    /// The future rebuild failed (the sheet stays open on the draft; the
    /// Build button un-busies and the error line explains).
    pub fn future_build_error(&mut self, e: &CoreError) {
        self.building = false;
        self.pending_future = None;
        self.future_error = confirm_error_message(e);
    }

    /// The [`FutureParams`] when ready (`None` = not ready).
    #[must_use]
    pub fn build_future(&self) -> Option<FutureParams> {
        if !self.future_ready() {
            return None;
        }
        let v = self.parse_expander();
        Some(future_params(v.blocks, v.seconds, v.tier))
    }

    // ── confirm (decisions 3 + 4) ──

    /// Push the field texts from the `SendReview` global into the VM and
    /// revalidate (the screen's "Build future" does this before validating
    /// — a belt: the fields already report every edit, P6-V01 / Fable 006).
    pub fn sync_expander_texts(&mut self, blocks: &str, days: &str, hours: &str, minutes: &str) {
        self.blocks = blocks.to_owned();
        self.days = days.to_owned();
        self.hours = hours.to_owned();
        self.minutes = minutes.to_owned();
        self.revalidate_future();
    }

    /// A `Core::confirm` is starting (the button goes busy — decision 4).
    pub fn begin_confirm(&mut self) {
        self.confirm_error.clear();
        self.confirming = true;
        // P6-AS10: the result's words depend on what went out.
        self.issue_confirm = self
            .draft_id()
            .zip(self.issue.as_ref().map(|i| i.kind.clone()));
    }

    /// A `Core::confirm` is in flight (the busy state).
    #[must_use]
    pub fn confirming(&self) -> bool {
        self.confirming
    }

    /// The `confirm` succeeded: the txid shows on the sheet (the toast and
    /// the back navigation are the caller's).
    pub fn finish_confirm_ok(&mut self, txid: Txid) {
        self.confirming = false;
        self.txid = Some(txid);
    }

    /// The `confirm` failed: the sheet STAYS open and the error line shows
    /// (the wiring clears the password field — decision 3; the user
    /// re-enters it, the old secret is never echoed).
    pub fn finish_confirm_err(&mut self, e: &CoreError) {
        self.confirming = false;
        // P6-AS9b: a mint's or a create's own words here too.
        self.confirm_error = match self.draft_id() {
            Some(id) => self.refusal_message(id, e),
            None => confirm_error_message(e),
        };
    }

    /// The error line under the password field ("" = none).
    #[must_use]
    pub fn confirm_error(&self) -> &str {
        &self.confirm_error
    }

    /// The sheet's draft was sent (P6-AS10).
    #[must_use]
    pub fn sent(&self) -> bool {
        self.txid.is_some()
    }

    /// The confirmed txid in display form ("" = not yet).
    #[must_use]
    pub fn txid_text(&self) -> String {
        self.txid.map(|t| t.to_string()).unwrap_or_default()
    }

    /// Confirm is enabled: a draft, nothing in flight and no result yet
    /// (decisions 3 + 4; the non-empty password gate is the screen's —
    /// the field's text lives in the `SendReview` global, not here).
    /// P6-X07 (finding 105): nothing while a future rebuild is pending —
    /// the held draft is the one shown before the edit; Confirm comes back
    /// when the rebuilt draft lands (`set_draft`). P6-X21: nor while the
    /// open expander shows terms the held draft does not carry
    /// ([`Self::terms_unbuilt`] — a failed build leaves them there).
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        self.draft.is_some()
            && !self.confirming
            && !self.building
            && self.txid.is_none()
            && !self.terms_unbuilt()
    }

    /// P6-X21 (delta review a5 GPT-2 F1): the open "Make this a Future"
    /// fields hold lock terms the held draft does not carry — typed and not
    /// built yet, or left by a failed rebuild. Confirm signs the held draft
    /// (plain, or the future as last built), so it waits until the shown
    /// terms are the draft's again: Build, or the terms put back. Over a
    /// plain draft the switch off is a way back too (no terms shown, the
    /// plain draft is what Confirm signs).
    ///
    /// P6-X53 (fix-check T6a, a5 Fable F1): over a FUTURE draft the switch
    /// off is not a way back. It reads as "a plain send", but the held draft
    /// is still the future (Confirm would lock the recipient's coins and pay
    /// the future fee), so Confirm waits until the switch is back on with
    /// the draft's own terms; the lock line says so
    /// ([`Self::FUTURE_SWITCH_OFF_NOTE`]). A plain send needs Cancel and
    /// Next (a plain re-draft on switch-off is left for v1.1).
    ///
    /// P6-X31 (fix-check a2 GPT F1): text that holds no valid value (a
    /// field error such as "Digits only", or days, hours and minutes that
    /// add up past the limit) counts as unbuilt terms too. It parses to no
    /// trigger, which used to compare equal to a plain draft's "no future":
    /// a future request then fell back to a confirmable plain send. Empty
    /// fields are still no terms (an open, empty expander confirms the
    /// held draft).
    #[must_use]
    pub fn terms_unbuilt(&self) -> bool {
        if !self.future_open {
            return self.future.is_some();
        }
        if self.expander_error().is_some() {
            return true;
        }
        let v = self.parse_expander();
        let shown = v
            .has_trigger()
            .then(|| future_params(v.blocks, v.seconds, v.tier));
        // P6-X76a: from "Send a future", the switch on with no terms is no
        // plain send.
        if shown.is_none() && self.future_wanted {
            return true;
        }
        shown != self.future
    }

    /// P6-V19b: what Confirm needs (the row, the code box or the password
    /// box) — set by the app VM from Core's lock status only, with Core's
    /// two-step flag (a window refusal then brings the right box back).
    pub fn set_auth(&mut self, auth: SheetAuth, second_factor: bool) {
        self.auth = auth;
        self.second_factor = second_factor;
    }

    /// P6-V19b: what Confirm needs now.
    #[must_use]
    pub fn auth(&self) -> SheetAuth {
        self.auth
    }

    /// P6-V19b: Core refused the confirm for the window
    /// (`SpendingWindowClosed`) or wants the code (`SecondFactorRequired`):
    /// the box comes back at once — the code box with two-step unlock on —
    /// and the draft stays for the retry. The app VM re-reads Core's status.
    pub fn window_shut(&mut self, code_required: bool) {
        if code_required {
            self.second_factor = true;
        }
        self.auth = if self.second_factor {
            SheetAuth::Code
        } else {
            SheetAuth::Password
        };
    }

    /// Cancel (decision 3): the draft is dropped — everything resets
    /// (the caller navigates back to the form; for an asset sheet the
    /// caller goes to the asset detail instead — P5-A4-1b).
    pub fn cancel(&mut self) {
        self.draft = None;
        self.future = None;
        // P6-X31 (fix-check a2 Fable F1): a rebuild still out lands stale.
        self.forget_build();
        self.reset_expander();
        self.confirming = false;
        self.confirm_error.clear();
        self.txid = None;
        self.asset_request = None;
        self.asset_display = None;
        self.issue = None;
        self.same_coins = false;
        // P6-V01 (Fable 008/009): Cancel empties the expander fields and the
        // password box (a typed password does not outlive the sheet).
        self.push_fields = true;
    }

    // ── internals ──

    /// Parse the expander fields (empty = trigger unset). P6-X76a: a 0 is
    /// "not this one" too, so a 0 in the blocks box sets no block trigger
    /// and a zero day, hour or minute adds nothing (the time trigger needs
    /// a total above zero).
    fn parse_expander(&self) -> DurationValues {
        let part = |t: &str| parse_duration_part(t).ok().flatten().filter(|&v| v > 0);
        let blocks = part(&self.blocks);
        let days = part(&self.days);
        let hours = part(&self.hours);
        let minutes = part(&self.minutes);
        let seconds = if days.is_none() && hours.is_none() && minutes.is_none() {
            None
        } else {
            dhd_to_seconds(days.unwrap_or(0), hours.unwrap_or(0), minutes.unwrap_or(0)).ok()
        };
        DurationValues {
            blocks,
            days,
            hours,
            minutes,
            seconds,
            tier: long_lock_tier(blocks, seconds),
        }
    }

    /// The expander text that holds no valid value: the first field parse
    /// error (signs / overflow, named by its field), else days, hours and
    /// minutes that each parse but add up past the limit (P6-X31,
    /// fix-check a2 GPT F1: that sum used to drop out silently — no
    /// trigger, no error line), else (P6-X76a) typed boxes that hold only
    /// zeros, so neither trigger is set: the first of them says "Must be
    /// more than zero". A 0 beside a set trigger is no error ("5 blocks,
    /// 0 hours" is blocks only — the owner's rc.1 notes). `None` = every
    /// typed field is a value.
    fn expander_error(&self) -> Option<String> {
        let fields = [
            (crate::i18n::tr("Blocks").into_owned(), self.blocks.as_str()),
            (crate::i18n::tr("Days").into_owned(), self.days.as_str()),
            (crate::i18n::tr("Hours").into_owned(), self.hours.as_str()),
            (
                crate::i18n::tr("Minutes").into_owned(),
                self.minutes.as_str(),
            ),
        ];
        let field_err = fields
            .iter()
            .find_map(|(name, text)| match parse_duration_part(text) {
                Ok(_) => None,
                Err(msg) => {
                    let name = name.as_str();
                    Some(crate::i18n::tr_args("{}: {}", &[name, &msg]))
                }
            });
        if field_err.is_some() {
            return field_err;
        }
        let v = self.parse_expander();
        if (v.days.is_some() || v.hours.is_some() || v.minutes.is_some())
            && let Err(e) = dhd_to_seconds(
                v.days.unwrap_or(0),
                v.hours.unwrap_or(0),
                v.minutes.unwrap_or(0),
            )
        {
            return Some(e);
        }
        if v.has_trigger() {
            return None;
        }
        fields
            .iter()
            .find(|(_, text)| !text.trim().is_empty())
            .map(|(name, _)| {
                let name = name.as_str();
                crate::i18n::tr_args(
                    "{}: {}",
                    &[name, crate::i18n::tr(MUST_BE_MORE_THAN_ZERO).as_ref()],
                )
            })
    }

    /// Revalidate after an edit / an ack change: the error line follows
    /// (1) [`Self::expander_error`] (a field parse error — 0 / signs /
    /// overflow — or a duration past the limit), else (2) the long-
    /// lock acks (decision 2: over a year needs the "I understand" box,
    /// over ten years BOTH — the tiers stack, P4F-1).
    fn revalidate_future(&mut self) {
        if let Some(e) = self.expander_error() {
            self.future_error = e;
            return;
        }
        let v = self.parse_expander();
        if !v.has_trigger() {
            // No trigger typed yet — neutral until the first edit.
            self.future_error.clear();
            return;
        }
        match v.tier {
            LongLockOverride::None => self.future_error.clear(),
            LongLockOverride::OverOneYear => {
                if self.ack_one_year {
                    self.future_error.clear();
                } else {
                    self.future_error =
                        crate::i18n::tr("Over one year — tick \"I understand\" to continue")
                            .into_owned();
                }
            }
            LongLockOverride::OverTenYears => {
                if self.ack_one_year && self.ack_ten_years {
                    self.future_error.clear();
                } else {
                    self.future_error = crate::i18n::tr(
                        "Over ten years — tick both \"I understand\" boxes to continue",
                    )
                    .into_owned();
                }
            }
        }
    }

    /// Pre-fill the expander fields from a future's params (the blocks
    /// count verbatim; the seconds decomposed to days/hours/minutes — zero
    /// parts stay empty, since `0` is a refused value).
    fn fill_expander_from(&mut self, p: &FutureParams) {
        self.blocks = p.maturity.map(|n| n.to_string()).unwrap_or_default();
        match p.lock_time.filter(|&s| s > 0) {
            Some(s) => {
                let (d, h, m) = seconds_to_dhd(i64::from(s));
                self.days = if d > 0 { d.to_string() } else { String::new() };
                self.hours = if h > 0 { h.to_string() } else { String::new() };
                self.minutes = if m > 0 { m.to_string() } else { String::new() };
            }
            None => {
                self.days.clear();
                self.hours.clear();
                self.minutes.clear();
            }
        }
        self.ack_one_year = false;
        self.ack_ten_years = false;
        self.revalidate_future();
    }

    /// Reset the expander to its closed, empty state.
    fn reset_expander(&mut self) {
        self.future_open = false;
        self.future_wanted = false; // P6-X76a
        self.blocks.clear();
        self.days.clear();
        self.hours.clear();
        self.minutes.clear();
        self.future_error.clear();
        self.ack_one_year = false;
        self.ack_ten_years = false;
        self.building = false;
    }
}

// ---------------------------------------------------------------------------
// The Core door + Slint wiring (the lock screen's pattern, pattern 19)

/// The `Core` door the review sheet uses: `draft_send` (the future
/// rebuild), `draft_asset_send` (P5-A4-1b: the asset spend) and `confirm`
/// (the password). Production is [`CoreDoor`] (the process `CoreHandle`);
/// the UI tests inject a fake (the card's "fake Core").
pub trait ReviewDoor: Send + Sync {
    /// Draft a spend; the result arrives through `on_done` (the GUI wraps
    /// it in `invoke_from_event_loop`).
    fn draft_send(
        &self,
        req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    );
    /// Draft an ASSET spend (P5-A4-1b); the result arrives through
    /// `on_done` (the GUI wraps it in `invoke_from_event_loop`) and the
    /// sheet opens through the SAME confirm path as a plain draft.
    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    );
    /// P6-AS10: `Core::draft_asset_mint` — one mint of an owned asset; the
    /// result arrives through `on_done` and opens the SAME sheet and confirm
    /// path. Default: `NotStarted` (a door without it mints nothing).
    fn draft_asset_mint(
        &self,
        _asset_id: String,
        on_done: Box<dyn FnOnce(Result<AssetMintDraft, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::NotStarted));
    }
    /// Confirm (broadcast) a draft with the password.
    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    );
    /// P6-V19b: `Core::lock_status` — what the review sheet's Confirm needs
    /// and the lock tooltip's sending half. Default: `NotStarted` — a door
    /// without it keeps the password box and the legacy `confirm` (every
    /// door written before this card).
    fn lock_status(
        &self,
        on_done: Box<dyn FnOnce(Result<LockStatus, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::NotStarted));
    }
    /// P6-V19b: `Core::confirm_unlocked` — the window is open (or "Ask again
    /// before sending" is off): no password, no code. Default:
    /// `WalletLocked` (a door without it never shows the row).
    fn confirm_unlocked(
        &self,
        _id: DraftId,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::WalletLocked));
    }
    /// P6-V19b: the code box — `Core::open_spending_window(Code)`, then
    /// `Core::confirm_unlocked` in the same command (the code opens the
    /// 5-minute window and the send goes inside it). Default:
    /// `SecondFactorRequired` (a door without it never shows the code box).
    fn confirm_with_code(
        &self,
        _id: DraftId,
        _code: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::SecondFactorRequired));
    }
    /// Save a payee label after a CONFIRMED send (P5-FX-009, the owner's D6):
    /// `Core::set_label(payee, Some(label))`. Default no-op — the fake doors
    /// in the UI tests record calls through an override, and a door without
    /// label support simply ignores them. Fire-and-forget: the outcome does
    /// not change the confirm flow (the send succeeded either way).
    fn set_label(&self, _address: Address, _label: String) {}
    /// "Send again at Priority (2 sat/vB)" (P6-V06, finding 004):
    /// `Core::redraft_at_priority(refused)` — a NEW draft over exactly the
    /// refused send's inputs, for review; the result arrives through
    /// `on_done` (the GUI wraps it in `invoke_from_event_loop`). Default:
    /// `UnknownDraft` — a door without it offers no button.
    fn redraft_at_priority(
        &self,
        _refused: DraftId,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::UnknownDraft));
    }
    /// Load the address book for the Send form (P6-M10, FINDINGS M10: the
    /// picker and the known-address rule): `Core::address_book`, book
    /// order; the rows arrive through `on_done` (the GUI wraps it in
    /// `invoke_from_event_loop`). Default: nothing loads — a door without
    /// book support leaves the picker empty (the UI test doors that don't
    /// exercise the book).
    fn address_book(&self, _on_done: BookDone) {}
}

/// The address-book load's completion (P6-M10): the book rows (address →
/// name, book order), or the transport error.
pub type BookDone = Box<dyn FnOnce(Result<Vec<(Address, String)>, CoreError>) + Send + 'static>;

/// The production door: the process [`CoreHandle`] (PLAN §7.4 — the only
/// path the UI has into `Core`).
#[derive(Clone)]
pub struct CoreDoor {
    handle: CoreHandle,
}

impl CoreDoor {
    /// Wrap a started handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self { handle }
    }
}

/// Flatten [`CoreHandle::call`]'s transport result into the Core API's own
/// (mod.rs's `flatten_result` pattern — the inner error is the real one).
fn flatten_core_result<T>(res: Result<Result<T, CoreError>, CoreError>) -> Result<T, CoreError> {
    match res {
        Ok(inner) => inner,
        Err(e) => Err(e),
    }
}

impl ReviewDoor for CoreDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.draft_send(req)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.draft_asset_send(req)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    fn draft_asset_mint(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(Result<AssetMintDraft, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.draft_asset_mint(&asset_id)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.confirm(id, password)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    /// P6-V19b: a slot read (no I/O), on the command thread like every
    /// call — an unlock's KDF holds the slot meanwhile.
    fn lock_status(
        &self,
        on_done: Box<dyn FnOnce(Result<LockStatus, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(|core, _rt| core.lock_status(), on_done);
    }

    fn confirm_unlocked(
        &self,
        id: DraftId,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.confirm_unlocked(id)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    fn confirm_with_code(
        &self,
        id: DraftId,
        code: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| {
                rt.block_on(async {
                    core.open_spending_window(SpendProof::Code(code)).await?;
                    core.confirm_unlocked(id).await
                })
            },
            move |res| on_done(flatten_core_result(res)),
        );
    }

    fn redraft_at_priority(
        &self,
        refused: DraftId,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.redraft_at_priority(refused)),
            move |res| on_done(flatten_core_result(res)),
        );
    }

    /// Save the payee label (P5-FX-009): fire-and-forget — the send
    /// already confirmed, so the outcome never surfaces to the UI.
    /// P6-BOOK-1 contract change: the replace flag — `true` keeps the
    /// pre-BOOK-2 silent-upsert behaviour (the ask-first confirm lands
    /// with P6-BOOK-2).
    fn set_label(&self, address: Address, label: String) {
        self.handle.call(
            move |core, rt| rt.block_on(core.set_label(address, Some(label), true)),
            |_| {},
        );
    }

    /// P6-M10: the Send form's book (read only — the same
    /// `Core::address_book` the address book screen loads).
    fn address_book(&self, on_done: BookDone) {
        self.handle
            .call(move |core, rt| rt.block_on(core.address_book()), on_done);
    }
}

/// Bring the row model `held` (a global's current model) to `rows` in place
/// (P6-V41b, finding 069 item 7): same length → only the changed rows are
/// set; another length → the whole list is swapped inside the same model.
/// Returns a new model to install only when `held` is not a `VecModel`
/// (the global's default before the first sync).
fn rows_in_place<T: Clone + PartialEq + 'static>(
    held: &ModelRc<T>,
    rows: Vec<T>,
) -> Option<ModelRc<T>> {
    let Some(model) = held.as_any().downcast_ref::<VecModel<T>>() else {
        return Some(ModelRc::new(VecModel::from(rows)));
    };
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return None;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
    None
}

/// Push every sheet state the screen renders onto the `SendReview` global
/// (the rows, the fees, the warnings, the expander, the confirm state).
pub fn sync_review(app: &App, vm: &mut ReviewVm) {
    let g = app.global::<SendReview>();
    g.set_sheet_open(vm.has_draft());
    g.set_has_future(vm.is_future());
    // P5-A4-1b: the sheet reviews an ASSET send (the title changes and the
    // future expander hides — an asset spend can't be a future).
    g.set_is_asset(vm.is_asset());
    // P6-AS10: a mint's title, rows and button ("" / none for a send).
    let issue = vm.issue().cloned().unwrap_or_default();
    g.set_issue_title(SharedString::from(issue.title));
    g.set_issue_note(SharedString::from(issue.note));
    g.set_issue_confirm(SharedString::from(issue.confirm));
    let issue_rows: Vec<crate::IssueRow> = issue
        .rows
        .into_iter()
        .map(|(label, value)| crate::IssueRow {
            label: SharedString::from(label),
            value: SharedString::from(value),
        })
        .collect();
    if let Some(m) = rows_in_place(&g.get_issue_rows(), issue_rows) {
        g.set_issue_rows(m);
    }
    // A mint shows its own rows: its RTM outputs are change only, and its
    // asset output has no unit here.
    let outputs = if vm.issue().is_some() {
        Vec::new()
    } else {
        vm.outputs()
    };
    let rows: Vec<crate::OutputRow> = outputs
        .into_iter()
        .map(|r| {
            // P5-FX-008: the kind + its label ride on the row (the screen
            // styles the change / own-wallet rows from them).
            let kind = r.kind.style();
            let kind_label = crate::i18n::tr(r.kind.label()).into_owned();
            crate::OutputRow {
                address: SharedString::from(r.address),
                amount: SharedString::from(r.amount),
                unit: SharedString::from(r.unit),
                kind: SharedString::from(kind),
                kind_label: SharedString::from(kind_label),
            }
        })
        .collect();
    // P6-V41b (finding 069 item 7): every expander key runs this sync — the
    // row models update in place (a changed row only) instead of being
    // replaced, which made Slint re-create every row per key.
    if let Some(m) = rows_in_place(&g.get_output_rows(), rows) {
        g.set_output_rows(m);
    }
    g.set_miner_fee(SharedString::from(vm.miner_fee_text()));
    // P6-X68: the changed-fee note ("" hides the row).
    g.set_fee_note(SharedString::from(vm.fee_note_text()));
    g.set_special_fee(
        vm.special_fee_text()
            .map(SharedString::from)
            .unwrap_or_default(),
    );
    g.set_total(SharedString::from(vm.total_text()));
    // P6-M4c: the Fee included rows ("Recipient gets" / "Fee" / "Total
    // sent").
    g.set_fee_included(vm.fee_included());
    // P6-V06-F1: a same-coins Priority re-draft hides the future expander.
    g.set_same_coins(vm.is_same_coins_redraft());
    g.set_recipient_gets(SharedString::from(vm.recipient_gets_text()));
    let warns: Vec<SharedString> = vm
        .warnings()
        .iter()
        .map(|w| SharedString::from(crate::i18n::tr_dyn(w)))
        .collect();
    if let Some(m) = rows_in_place(&g.get_warnings(), warns) {
        g.set_warnings(m);
    }
    // The expander. P6-V01 (Fable 001/006): the field texts are written
    // only when the VM means to replace them (a new draft, a cancel) —
    // with the two-way kit binding a write lands under the cursor, so the
    // VM never echoes (or normalises) what the user is typing.
    g.set_future_open(vm.future_open());
    if vm.push_fields {
        g.set_blocks_text(SharedString::from(vm.blocks_text()));
        g.set_days_text(SharedString::from(vm.days_text()));
        g.set_hours_text(SharedString::from(vm.hours_text()));
        g.set_minutes_text(SharedString::from(vm.minutes_text()));
        // A new review starts with an empty password box (Fable 008) — and
        // an empty code box (P6-V19b).
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        vm.push_fields = false;
    }
    // P6-V19b: what Confirm needs (Core's lock status, through the app VM):
    // the row, the code box or the password box. A changed mode empties
    // both boxes, so nothing typed for one shows in the other (the code box
    // is not masked).
    let unlocked = vm.auth() == SheetAuth::Unlocked;
    let code_shown = vm.auth() == SheetAuth::Code;
    if g.get_unlocked() != unlocked || g.get_code_shown() != code_shown {
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
    }
    g.set_unlocked(unlocked);
    g.set_code_shown(code_shown);
    g.set_future_error(SharedString::from(vm.future_error()));
    // P6-X21-R: Build is off while a confirm is out; P6-X31 (fix-check a2
    // GPT F5): and once it sent — the rule `begin_future_build` applies.
    g.set_future_ready(vm.can_build());
    g.set_need_one_year(vm.required_tier() >= LongLockOverride::OverOneYear);
    g.set_need_ten_years(vm.required_tier() >= LongLockOverride::OverTenYears);
    g.set_ack_one_year(vm.ack_one_year());
    g.set_ack_ten_years(vm.ack_ten_years());
    g.set_building(vm.building());
    g.set_lock_line(SharedString::from(vm.lock_line_text()));
    // The confirm (the password itself stays in the global — the field
    // two-way binds it; here only the outcome state).
    g.set_confirming(vm.confirming());
    g.set_confirm_enabled(vm.can_confirm());
    g.set_confirm_error(SharedString::from(vm.confirm_error()));
    g.set_txid(SharedString::from(vm.txid_text()));
}

/// Apply a future-rebuild `Core::draft_send` result on the UI thread —
/// the body of [`wire_review`]'s `invoke_from_event_loop` (the door
/// callback fires on the command thread, so the UI work hops there; the
/// headless tests call this directly with the door's result). Success
/// opens the sheet on route 11 (the future review — the expander is
/// pre-filled from the draft's params by [`ReviewVm::set_draft`]);
/// failure keeps the sheet on the current draft and shows the error line
/// (Build un-busies).
///
/// P6-W36 (X21-R R-N2): a result for a rebuild that is no longer pending
/// (the sheet was cancelled meanwhile: Escape, Cancel, Home, a lock) is
/// dropped. The cancel cleared the rebuild's terms, so the draft would show
/// as a plain one with no lock line though Core built it as a Future, and
/// its error line would land on a sheet that never asked.
pub fn apply_draft_result(
    app: &App,
    vm: &mut ReviewVm,
    res: Result<Draft, CoreError>,
    via_channel: bool,
) {
    if !vm.building() {
        return;
    }
    match res {
        Ok(draft) => {
            vm.set_draft(draft);
            if !via_channel {
                app.global::<crate::Router>().set_route(11); // Screen::SendReviewFuture
            }
        }
        Err(e) => vm.future_build_error(&e),
    }
    sync_review(app, vm);
}

/// P6-X31 (fix-check a2: Fable F1, GPT F2): a "Build future send" result
/// on the UI thread — the body of [`wire_review`]'s event-loop hop (the
/// testing backend never runs that hop; the UI tests call this with the
/// door's result and the press's ticket). It applies only while the sheet
/// still waits for that rebuild ([`ReviewVm::awaits_build`]). After a
/// Cancel, Escape, Home or lock, a new request or another draft, the result
/// is dropped (Core's draft expires unused): it never reopens the sheet,
/// never clears a later confirm's busy state and never touches the forms'
/// guards. A fresh success opens route 11 through the result channel only
/// after the draft is on the sheet (the pump then pushes the route).
/// Returns whether the result was applied.
pub fn land_future_build(
    app: &App,
    review: &Mutex<ReviewVm>,
    sheet_tx: Option<&std::sync::mpsc::Sender<super::VmResult>>,
    ticket: u64,
    res: Result<Draft, CoreError>,
) -> bool {
    let mut guard = review.lock().unwrap_or_else(|p| p.into_inner());
    if !guard.awaits_build(ticket) {
        return false;
    }
    let opened = res.is_ok();
    apply_draft_result(app, &mut guard, res, sheet_tx.is_some());
    drop(guard);
    if opened && let Some(tx) = sheet_tx {
        let _ = tx.send(super::VmResult::SendSheetOpen { future: true });
    }
    true
}

/// The "Sent" toast text (P5-FX-010): the txid as first 8…last 8 hex
/// digits — full enough to find the payment, short enough for the toast
/// (the full id stays in the txid line and the wallet's history).
#[must_use]
pub fn sent_toast_message(txid: Txid) -> String {
    let hex = format!("{txid}");
    let head = &hex[..8];
    let tail = &hex[hex.len() - 8..];
    crate::i18n::tr_args("Sent {}…{}", &[head, tail])
}

/// Apply a `Core::confirm` result on the UI thread — the body of
/// [`wire_review`]'s `invoke_from_event_loop` (the headless tests call
/// this directly with the door's result). Success shows the txid, fires
/// the "Sent" toast (4 s dwell, like AppVm's) and navigates home; a
/// failure (a wrong password) keeps the sheet open with the error line
/// (decision 3). The password field is cleared on BOTH outcomes (closed
/// lane: the secret is wiped after the call either way).
///
/// P5-FX-010: when the app VM wires the flow, the ROUTER move and the
/// queued toast ride the result channel (`VmResult::SendConfirmed` /
/// `SendSheetClosed`) — pass `via_channel` as `true` from the closures
/// (they post the markers) so the direct route/toast writes below are
/// skipped — otherwise the toast would show TWICE (the direct write plus
/// the queued one the pump promotes). The headless tests call this
/// function alone with `false` (the no-app-VM fallback).
pub fn finish_confirm(
    app: &App,
    vm: &mut ReviewVm,
    res: Result<Txid, CoreError>,
    via_channel: bool,
) {
    match res {
        Ok(txid) => {
            vm.finish_confirm_ok(txid);
            if !via_channel {
                app.set_toast_ticks(20);
                app.invoke_toast_show(sent_toast_message(txid).into());
                app.global::<crate::Router>().set_route(5); // Screen::Home
            }
        }
        Err(e) => vm.finish_confirm_err(&e), // sheet stays open
    }
    app.global::<SendReview>().set_password(SharedString::new());
    // P6-V19b (008/009): the code box empties on both outcomes too.
    app.global::<SendReview>().set_code(SharedString::new());
    sync_review(app, vm);
}

/// Save the payee's label for a CONFIRMED plain send (P5-FX-009, the owner's
/// D6): the form's label reaches the address book with
/// `Core::set_label(payee, Some(label))` — NON-EMPTY labels only (an empty
/// one must not wipe an existing book entry), and plain sends only (an
/// asset sheet's recorded `request` is `None` — its spend carries no form
/// label). Fire-and-forget: the send already confirmed, so the outcome
/// never changes the confirm flow.
pub fn save_payee_label(review: &ReviewVm, door: &Arc<dyn ReviewDoor>) {
    let Some(req) = review.request() else {
        return; // an asset sheet — no form label to save
    };
    let Some(label) = req.label.as_deref() else {
        return; // non-empty only
    };
    door.set_label(req.to.clone(), label.to_owned());
}

/// A confirm's completion (the door wraps the Core result).
type ConfirmDone = Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>;

/// What the review sheet's Confirm sends with (P6-V19b): nothing (the
/// "Unlocked" row), the code box, or the password box.
enum ConfirmProof {
    Unlocked,
    Code(SecretString),
    Password(SecretString),
}

impl ConfirmProof {
    /// A box mode with an empty box (the row needs nothing).
    fn is_blank(&self) -> bool {
        match self {
            Self::Unlocked => false,
            Self::Code(s) | Self::Password(s) => s.is_empty(),
        }
    }
}

/// Land a confirm's result on the UI thread (the confirm-pressed handler's
/// `invoke_from_event_loop` body, a function since P6-V19b so the headless
/// tests can deliver a result the way the event loop does).
///
/// A success closes the sheet through the result channel (Home + the
/// "Sent …" toast); a refusal that keeps the sheet ([`keeps_sheet_open`]:
/// a wrong password, the sending window closed, a code problem) stays on
/// it with the error and empty boxes; any other failure closes it with its
/// own message. P6-V19b: `SpendingWindowClosed` / `SecondFactorRequired`
/// switch the sheet to its box at once (the draft stays) and ask the app VM
/// to re-read Core's lock status (`VmResult::SpendWindowShut`).
pub fn land_confirm(
    app: &App,
    review: &Arc<Mutex<ReviewVm>>,
    send_vm: &Arc<Mutex<SendVm>>,
    door: &Arc<dyn ReviewDoor>,
    sheet_tx: Option<&mpsc::Sender<super::VmResult>>,
    id: DraftId,
    res: Result<Txid, CoreError>,
) {
    let mut guard = review.lock().unwrap_or_else(|p| p.into_inner());
    // The sheet's kind BEFORE the result: an ASSET sheet (P5-A4-1b) closed
    // by a sent confirm must bring the router top back to Home through the
    // result channel (this function may not hold the `Rc<AppVm>`).
    let asset_sheet = guard.is_asset();
    // P6-X31-R (C1, belt): the sheet holds ANOTHER draft than the one this
    // result is for. No draft lands on a sheet whose Confirm is out or was
    // left (`apply_plain_draft`, `AppVm::apply_asset_draft`), so this is not
    // reachable today. If it ever is, the result must not touch that sheet:
    // a "Wrong password" shown on it would have the retyped password sign
    // the other draft. The result becomes a toast and the other sheet keeps
    // its state.
    //
    // P6-X31-d1 (C4): a success is a toast too (`SendSentToast`; the
    // `SendConfirmed` it used to post reset the router to Home under that
    // sheet). While that sheet's own Confirm is out the forms' guards are
    // its send's, so they stay: its own result ends them. Otherwise they
    // end as usual.
    let other_sheet = guard.draft_id().is_some_and(|held| held != id);
    // P6-AS9b: a create's result goes to its form too (posted last, after
    // the sheet's own results): sent = the form empties and the list shows
    // the asset; the name is taken = the fields stay.
    let created = guard.confirmed_create(id).map(str::to_owned);
    let outcome = CreateOutcome::of(&res);
    let landed = |name: String, message: Option<String>| {
        super::VmResult::AssetCreate(AssetCreateResult::Landed {
            name,
            outcome,
            message,
        })
    };
    if other_sheet {
        let other_confirming = guard.confirming();
        let refusal = res.as_ref().err().map(|e| guard.refusal_message(id, e));
        drop(guard);
        if let Some(tx) = sheet_tx {
            match (&res, refusal) {
                (Ok(txid), _) => {
                    let _ = tx.send(super::VmResult::SendSentToast { txid: *txid });
                }
                (Err(_), Some(m)) => {
                    let _ = tx.send(super::VmResult::SendErrorToast(m));
                }
                (Err(_), None) => {}
            }
        }
        if other_confirming {
            return;
        }
        let mut sg = send_vm.lock().unwrap_or_else(|p| p.into_inner());
        sg.end_draft();
        if res.is_ok() {
            sg.send_confirmed();
        }
        sync(app, &mut sg);
        drop(sg);
        if let Some(tx) = sheet_tx {
            let _ = tx.send(super::VmResult::ConfirmLanded { refusal: None });
            if let Some(name) = created {
                let _ = tx.send(landed(name, None));
            }
        }
        return;
    }
    // P6-V06 (finding 004): a plain send the network refused for its fee
    // asks Core for the Priority re-draft over the SAME inputs; the button
    // shows only if it lands.
    // P6-AS9b (A4 review C4): never for a mint or a create, also when its
    // sheet is gone.
    let priority_retry =
        priority_retry_request(&guard, &res).filter(|_| !guard.confirmed_issue(id));
    // P6-V19b: the window shut under the sheet — the box shows now, the
    // draft stays, and the app VM re-reads the status.
    let window_shut = match &res {
        Err(CoreError::SpendingWindowClosed) => Some(false),
        Err(CoreError::SecondFactorRequired) => Some(true),
        _ => None,
    };
    if let Some(code_required) = window_shut {
        guard.window_shut(code_required);
        if let Some(tx) = sheet_tx {
            let _ = tx.send(super::VmResult::SpendWindowShut { code_required });
        }
    }
    // P5-FX-010: the confirm's ROUTER moves and toasts ride the result
    // channel: a SUCCESS (plain or asset) lands the stack on Home with the
    // queued "Sent …" toast; a broadcast (or other failure the sheet does
    // not keep) closes the sheet with its own message — never "the draft
    // expired" (that answer belongs to a re-draft, which this never takes).
    if let Ok(txid) = &res
        && let Some(tx) = sheet_tx
    {
        let _ = tx.send(super::VmResult::SendConfirmed { txid: *txid });
    } else if let Err(e) = &res
        && !keeps_sheet_open(e)
        && let Some(tx) = sheet_tx
    {
        let _ = tx.send(super::VmResult::SendSheetClosed);
        // A create's refusal shows on its form (`landed`, below).
        if created.is_none() {
            let _ = tx.send(super::VmResult::SendErrorToast(
                guard.refusal_message(id, e),
            ));
        }
    }
    // P5-FX-009 (the owner's D6): a CONFIRMED plain send saves the form's
    // label for the payee (non-empty only, fire-and-forget).
    if res.is_ok() {
        save_payee_label(&guard, door);
    }
    let sent = res.is_ok();
    // P6-V06-F1: an `UnknownDraft` answer drops a waiting "Send again at
    // Priority" offer (its draft is gone too).
    let failed = res.as_ref().err().cloned();
    finish_confirm(app, &mut guard, res, sheet_tx.is_some());
    drop(guard);
    // P6-X07 (findings 102 / 302): the asset sheet's router top goes Home
    // only when the sheet really closes (sent, or a failure it does not
    // keep). A refusal the user answers on the sheet (a wrong password or
    // code, the window shut) leaves it open with the error and the draft.
    let sheet_closed = sent || failed.as_ref().is_some_and(|e| !keeps_sheet_open(e));
    if asset_sheet
        && sheet_closed
        && let Some(tx) = sheet_tx
    {
        let _ = tx.send(super::VmResult::ReviewSheetClosed);
    }
    // The draft lifecycle is over (broadcast, or the sheet is done with it):
    // the form un-busies so Next works again when the user returns to it.
    let mut sg = send_vm.lock().unwrap_or_else(|p| p.into_inner());
    sg.end_draft();
    // P6-M4c: Fee included is off for every new send.
    if sent {
        sg.send_confirmed();
        sync(app, &mut sg);
    }
    if let Some(e) = &failed {
        sg.confirm_failed(e);
        sync(app, &mut sg);
    }
    drop(sg);
    // P6-X21 (delta review a2 F1): the confirm is over, whatever its result
    // — a sheet left while it ran (a lock, Home, Escape) unfreezes the send
    // forms now, and a refusal the sheet would have shown becomes a toast.
    if let Some(tx) = sheet_tx {
        let refusal = failed
            .as_ref()
            .filter(|e| keeps_sheet_open(e))
            .map(confirm_error_message);
        let _ = tx.send(super::VmResult::ConfirmLanded { refusal });
        if let Some(name) = created {
            let message = failed
                .as_ref()
                .filter(|e| !keeps_sheet_open(e))
                .map(create_error_message);
            let _ = tx.send(landed(name, message));
        }
    }
    if let Some(request) = priority_retry {
        request_priority_redraft(app, send_vm, door, id, request);
    }
}

/// Hook the `SendReview` global's callbacks to the VM (plus the `Core`
/// calls through `door` — the "real `Core::draft_send` + sheet" this card
/// replaces the P5-A3-1 stub with; the app bootstrap calls this beside
/// [`wire`]):
///
/// - every expander edit / ack / toggle reaches the VM and `sync_review`
///   pushes the result state back (the error line, the readiness, the
///   lock line);
/// - `build-future-pressed` fires `Core::draft_send` with the rebuilt
///   request (the future wrapper added) and — when it lands — opens the
///   sheet on route 11 (the future review);
/// - `confirm-pressed` takes the held password (it is wiped from the VM
///   immediately) and fires `Core::confirm`; a wrong password keeps the
///   sheet open with the error and a cleared field (decision 3), success
///   shows the txid plus the "Sent" toast and navigates home (route 5);
///   P6-V19b: with the sending window open (or the switch off) the sheet
///   shows the "Unlocked" row and Confirm fires `Core::confirm_unlocked`;
///   with 2FA and the window shut, the code box opens the window first;
/// - `lock-now-pressed` (P6-V19b) cancels the sheet and locks the wallet;
/// - `cancel-pressed` drops the draft and navigates back to the form
///   (route 9).
///
/// The closures capture only the shared state — never the window — so the
/// callback table does not pin the app (cookbook pattern 3/4 wiring).
///
/// `app_vm` (P5-A4-1b, P5-FX-010): the app VM, when available — the sheet's
/// navigation and toasts ride the result channel (the door closures are
/// `Send`-constrained): open pushes the sheet route (`VmResult::SendSheetOpen`),
/// cancel / a non-password error pop it (`VmResult::SendSheetClosed`), a
/// sent confirm resets the stack to Home and queues the "Sent …" toast
/// (`VmResult::SendConfirmed`), failures toast through
/// `VmResult::SendErrorToast`. `None` (tests without an app VM) keeps the
/// direct route/toast writes (the headless tests drive the apply functions
/// alone).
pub fn wire_review(
    app: &Rc<App>,
    review: &Arc<Mutex<ReviewVm>>,
    send_vm: &Arc<Mutex<SendVm>>,
    door: &Arc<dyn ReviewDoor>,
    app_vm: Option<&Rc<Mutex<super::AppVm>>>,
) {
    // The ASSET sheet's close paths reach the app VM (P5-A4-1b): the
    // cancel handler is a direct UI-thread callback (it may keep the `Rc`);
    // the confirm closure is `Send` (command thread → event loop), so it
    // posts a marker through the VM's result channel instead.
    let av = app_vm.cloned();
    let sheet_tx = app_vm.map(|a| a.lock().unwrap_or_else(|p| p.into_inner()).results_sender());
    // `invoke_from_event_loop` closures are `Send` (command thread -> UI
    // thread), so they upgrade a `Weak<App>` and lock `Arc` VMs; the direct
    // callbacks run on the UI thread and may keep the `Rc` handles. Each
    // async callback gets its own `Weak` (a `Weak` is not `Copy`, so the
    // first `move` closure would own the shared one).
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_future_toggled(move |open: bool| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_future_open(open);
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_blocks_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_blocks(text.as_str());
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_days_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_days(text.as_str());
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_hours_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_hours(text.as_str());
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_minutes_edited(move |text: SharedString| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_minutes(text.as_str());
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_ack_one_year_changed(move |on: bool| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_ack_one_year(on);
            sync_review(&a, &mut guard);
        });
    let a = app.clone();
    let v = review.clone();
    app.global::<SendReview>()
        .on_ack_ten_years_changed(move |on: bool| {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_ack_ten_years(on);
            sync_review(&a, &mut guard);
        });
    // The "Make this a Future" build: the VM validates (the error line says
    // why not), then the door drafts the future; the result opens the sheet
    // on route 11 (the future review screen).
    let s = send_vm.clone();
    let a = app.clone();
    let v = review.clone();
    let d = Arc::clone(door);
    let stx = sheet_tx.clone(); // the build-future closure owns this clone
    app.global::<SendReview>().on_build_future_pressed(move || {
        let req = {
            let g = a.global::<SendReview>();
            // A belt (the fields report every edit — P6-V01 / Fable 006):
            // pull the field texts from the global into the VM so the
            // validation sees exactly what the boxes show.
            let (b, d_, h, m) = (
                g.get_blocks_text().to_string(),
                g.get_days_text().to_string(),
                g.get_hours_text().to_string(),
                g.get_minutes_text().to_string(),
            );
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            guard.sync_expander_texts(&b, &d_, &h, &m);
            // P6-X21-R: `None` also when no base request is recorded
            // (unreachable in the app flow): nothing starts then.
            let r = guard.begin_future_request();
            // P6-X31: the result carries this rebuild's ticket back.
            let ticket = guard.build_ticket();
            sync_review(&a, &mut guard);
            r.map(|r| (r, ticket))
        };
        let Some((req, ticket)) = req else {
            return; // not ready — the error line explains
        };
        let weak2 = a.as_weak();
        let v2 = v.clone();
        let stx2 = stx.clone(); // per-press: the inner FnOnce owns its own clone
        d.draft_send(
            req,
            Box::new(move |res| {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(a2) = weak2.upgrade() else {
                        return;
                    };
                    let _ = land_future_build(&a2, &v2, stx2.as_ref(), ticket, res);
                });
            }),
        );
    });
    // Confirm (decisions 3 + 4): the button is gated on `can_confirm`
    // (a draft, nothing in flight, no result yet) plus the box the sheet
    // shows: the password box or (P6-V19b) the code box must hold text;
    // the "Unlocked" row needs none. The busy state makes double-submit
    // impossible. The box is read from the global at press, wrapped in a
    // `SecretString`, and both boxes are cleared at once and on BOTH
    // outcomes (decision 3: a wrong password keeps the sheet open with the
    // error and a cleared field; a success navigates home).
    //
    // P6-V19b: the sheet's mode (Core's lock status, through the app VM —
    // never a flag of the GUI's own) picks the Core call: the row →
    // `confirm_unlocked`; the code box → `open_spending_window(Code)` then
    // `confirm_unlocked`; the password box → the legacy `confirm(draft,
    // password)`.
    let a = app.clone();
    let v = review.clone();
    let d = Arc::clone(door);
    app.global::<SendReview>().on_confirm_pressed(move || {
        let (id, proof) = {
            let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
            if !guard.can_confirm() {
                sync_review(&a, &mut guard);
                return;
            }
            // The box DATA lives in the global (the fields two-way bind
            // it); read it straight into a SecretString and clear both
            // boxes immediately (the secret is never held twice).
            let g = a.global::<SendReview>();
            let proof = match guard.auth() {
                SheetAuth::Unlocked => ConfirmProof::Unlocked,
                SheetAuth::Code => ConfirmProof::Code(SecretString::new(g.get_code().to_string())),
                SheetAuth::Password => {
                    ConfirmProof::Password(SecretString::new(g.get_password().to_string()))
                }
            };
            if proof.is_blank() {
                // Nothing typed yet — leave the sheet alone (the Confirm
                // button is disabled, so this is defensive).
                sync_review(&a, &mut guard);
                return;
            }
            guard.begin_confirm();
            let id = guard.draft_id().unwrap_or(DraftId(0));
            g.set_password(SharedString::new());
            g.set_code(SharedString::new());
            sync_review(&a, &mut guard);
            (id, proof)
        };
        let weak2 = a.as_weak();
        let v2 = v.clone();
        let s2 = s.clone(); // per-press: the inner FnOnce owns its own Arc
        let tx2 = sheet_tx.clone(); // per-press: the inner FnOnce owns its clone
        let dd = d.clone(); // per-press: the label save needs its own door Arc
        let on_done: ConfirmDone = Box::new(move |res| {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(a2) = weak2.upgrade() else {
                    return;
                };
                land_confirm(&a2, &v2, &s2, &dd, tx2.as_ref(), id, res);
            });
        });
        match proof {
            ConfirmProof::Unlocked => d.confirm_unlocked(id, on_done),
            ConfirmProof::Code(code) => d.confirm_with_code(id, code, on_done),
            ConfirmProof::Password(pw) => d.confirm(id, pw, on_done),
        }
    });
    // P6-V19b: "Lock now" on the sheet's "Unlocked" row — the draft is
    // cancelled (back to the form) and the wallet locks through the lock
    // button's path. Without an app VM (headless tests) there is no lock.
    let av_lock = av.clone();
    app.global::<SendReview>().on_lock_now_pressed(move || {
        if let Some(av) = &av_lock {
            super::with_vm(av, |vm| {
                vm.sheet_lock_now();
                vm.sync_all();
            });
        }
    });
    // Cancel (decision 3): drop the draft, back to the form — which
    // un-busies (the draft lifecycle ended; Next is usable again). For an
    // ASSET sheet (P5-A4-1b) there is no send form behind it: back goes to
    // the asset detail (route 13), where the form stays as the user left it
    // — and the router top (the pump path pushed SendReview) pops back so a
    // later result pump doesn't write the sheet route (10) again.
    //
    // P5-FX-010: with the app VM wired, the cancel goes through it for
    // BOTH sheet kinds — `send_sheet_cancelled` pops whichever sheet route
    // owns the router top (plain: back to the form's route 9; asset: back
    // to the asset detail's route 13) and drops the sheet's state; the
    // direct route write below stays only for the no-app-VM fallback.
    let a = app.clone();
    let v = review.clone();
    let s = send_vm.clone();
    let av = av.clone();
    app.global::<SendReview>().on_cancel_pressed(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        // P6-X21: Cancel is disabled while the confirm runs (a belt here: a
        // cancel now would end the forms' guard while Core still sends).
        if guard.confirming() {
            sync_review(&a, &mut guard);
            return;
        }
        // The return target is the ASSET sheet's own: captured BEFORE
        // `cancel` clears the asset context.
        let back_to_assets = guard.is_asset();
        guard.cancel();
        sync_review(&a, &mut guard);
        drop(guard);
        if let Some(av) = &av {
            // P6-H2: do NOT hold a SendVm guard across this call.
            // `send_sheet_cancelled` ends the draft itself — it locks the
            // SAME `Arc<Mutex<SendVm>>` that `wire_send` bound onto the app
            // VM. The old code locked SendVm here and, with that guard
            // still alive, re-locked it inside `send_sheet_cancelled` on the
            // same UI thread: a `std::sync::Mutex` re-lock is a deadlock
            // (the ui-shots wedge behind this card). The draft is ended on
            // BOTH paths — here by the app VM, in the `else` arm below by
            // the direct lock — so the form un-busies either way.
            super::with_vm(av, |vm| {
                vm.send_sheet_cancelled();
                vm.sync_all();
            });
        } else {
            let mut sg = s.lock().unwrap_or_else(|p| p.into_inner());
            sg.end_draft(); // a no-op for an asset sheet (its form never armed)
            drop(sg);
            a.global::<crate::Router>()
                .set_route(if back_to_assets { 13 } else { 9 }); // AssetDetail / Send
        }
    });
}

/// The review-side of the form's `next-pressed` (the P5-A3-2 replacement
/// for [`wire`]'s placeholder handler): Next builds the request, arms the
/// form's in-flight guard and fires the real `Core::draft_send`; the
/// result opens the sheet on route 10 (or rides the toast on failure).
/// Registered AFTER [`wire`] at app bootstrap — the callbacks replace
/// (last registration wins), so the app runs the real flow while
/// `wire`'s form-field handlers stay intact.
///
/// `app_vm` (P5-FX-010): when the app VM wires the flow, a landed draft
/// posts `VmResult::SendSheetOpen` through its result channel (the router
/// then pushes the sheet route); `None` keeps the direct route write only.
pub fn wire_next_review(
    app: &Rc<App>,
    send_vm: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    door: &Arc<dyn ReviewDoor>,
    app_vm: Option<&Rc<std::sync::Mutex<super::AppVm>>>,
) {
    let a = app.clone();
    let s = send_vm.clone();
    let v = review.clone();
    let d = Arc::clone(door);
    // P5-FX-010: the app VM's result channel, cloned up front (the door
    // closure is `Send` — it may post, it may not hold the `Rc`).
    let sheet_tx = app_vm.map(|a| a.lock().unwrap_or_else(|p| p.into_inner()).results_sender());
    // P6-V06: the "Send again at Priority" button opens the review on
    // Core's re-draft (taken from the offer; nothing is sent here).
    {
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let v2 = review.clone();
        let tx = sheet_tx.clone();
        app.global::<SendForm>().on_priority_again_pressed(move || {
            let _ = start_priority_review(&a2, &s2, &v2, tx.as_ref());
        });
    }
    app.global::<SendForm>().on_next_pressed(move || {
        // `start_review` returns false while the form isn't complete —
        // the double-send guard (Next is disabled anyway).
        let _ = start_review(&a, &s, &v, &d, sheet_tx.as_ref());
    });
    // P6-M4a (FINDINGS M4/M11): the Send-all preview — the field callbacks
    // [`wire`] registers that can change what the sweep or the
    // over-balance check sees (Send all, address, amount, fiat mode,
    // preset, custom rate; and the balance below), extended to (re)fire
    // the preview `draft_send` (a draft; never broadcast) whenever the
    // form needs the sweep's fee: Send all on, or the over-balance error's
    // offer. Last registration wins, so these REPLACE `wire`'s handlers
    // and keep their behaviour (same VM call, same sync). The label edit
    // stays `wire`'s: it moves neither the amount nor the balance.
    {
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_max_toggled(move |on: bool| {
            let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_max(on);
            drop(guard);
            sync_and_maybe_fire(&a2, &s2, &d2);
        });
    }
    {
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>()
            .on_address_edited(move |text: SharedString| {
                let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
                guard.set_address(text.as_str());
                drop(guard);
                sync_and_maybe_fire(&a2, &s2, &d2);
            });
    }
    {
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>()
            .on_preset_changed(move |index: i32| {
                let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(p) = preset_from_index(index) {
                    guard.set_preset(p);
                }
                drop(guard);
                sync_and_maybe_fire(&a2, &s2, &d2);
            });
    }
    {
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>()
            .on_custom_rate_edited(move |text: SharedString| {
                let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
                guard.set_custom_rate(text.as_str());
                drop(guard);
                sync_and_maybe_fire(&a2, &s2, &d2);
            });
    }
    {
        // P6-M4a-F1 (P6-M4a-R finding 1): the amount edit is what CREATES
        // the over-balance error, so it must (re)fire the preview too —
        // without it the offer's fee never landed in the running app
        // (`vm::wire_send`), and "Send all instead" stayed hidden.
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>()
            .on_amount_edited(move |text: SharedString| {
                let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
                guard.set_amount(text.as_str());
                drop(guard);
                sync_and_maybe_fire(&a2, &s2, &d2);
            });
    }
    {
        // P6-M4a-F1: the fiat toggle re-reads the same text in the other
        // unit, so it can cross the balance just like an edit.
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_fiat_toggled(move |on: bool| {
            let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
            let _ = guard.set_mode(if on {
                AmountMode::Fiat
            } else {
                AmountMode::Rtm
            }); // the resulting mode is synced below
            drop(guard);
            sync_and_maybe_fire(&a2, &s2, &d2);
        });
    }
    {
        // The balance is flushed from `handle_flush` WHILE the VM lock is
        // held — the property-changed callback fires inside that lock, so
        // the fire decision is deferred to the next event-loop tick: a
        // single-shot `Timer` fires on the UI thread (the lock is released
        // by then; firing synchronously would deadlock), and its closure
        // may keep the app's `Rc` (no Send boundary — unlike
        // `invoke_from_event_loop`).
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_spendable_text_changed(move || {
            let a3 = a2.clone();
            let s3 = s2.clone();
            let d3 = Arc::clone(&d2);
            slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
                fire_sweep_preview(&a3, &s3, &d3);
            });
        });
    }
    {
        // P6-M10: a picked contact moves the address — like an address
        // edit, it may (re)fire the Send-all preview (replaces
        // `wire_book`'s two pick handlers; same VM call, same sync).
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_book_picked(move |row: i32| {
            let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
            if let Ok(row) = usize::try_from(row) {
                guard.pick_book(row);
            }
            drop(guard);
            sync_and_maybe_fire(&a2, &s2, &d2);
        });
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_book_chosen(move || {
            let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
            guard.choose_book();
            drop(guard);
            sync_and_maybe_fire(&a2, &s2, &d2);
        });
    }
    {
        // P6-M10 (FINDINGS M10): the Send screen was shown — the picker
        // starts closed and the book (re)loads through the door, so a
        // contact saved since (a labelled send's payee, an address book
        // edit) is known on this visit. The rows land through
        // `apply_book_result` on the UI thread.
        let a2 = app.clone();
        let s2 = send_vm.clone();
        let d2 = Arc::clone(door);
        app.global::<SendForm>().on_shown(move || {
            let mut guard = s2.lock().unwrap_or_else(|p| p.into_inner());
            guard.close_book();
            sync(&a2, &mut guard);
            drop(guard);
            load_book(&a2, &s2, &d2);
        });
    }
}

/// P6-M4a: sync the form state after an edit, then (re)fire the
/// Send-all preview if the form needs the sweep's fee (the two locks
/// never overlap — sync first, then the fire check).
fn sync_and_maybe_fire(app: &Rc<App>, send_vm: &Arc<Mutex<SendVm>>, door: &Arc<dyn ReviewDoor>) {
    let mut guard = send_vm.lock().unwrap_or_else(|p| p.into_inner());
    sync(app, &mut guard);
    drop(guard);
    fire_sweep_preview(app, send_vm, door);
}

/// P6-M4a (FINDINGS M4/M11): (re)fire the Send-all preview `draft_send`
/// when the form needs the sweep's fee — Send all on, or the
/// over-balance error (whose "Send all instead" offer needs the fee to
/// know a sweep would still pay above dust). Nothing is broadcast: it
/// is a draft, and Core's drafts expire on their own. The double-fire
/// guard is the VM's `sweep_in_flight` flag; stale results (the inputs
/// moved while in flight) are dropped by [`SendVm::apply_sweep_preview`].
fn fire_sweep_preview(app: &Rc<App>, send_vm: &Arc<Mutex<SendVm>>, door: &Arc<dyn ReviewDoor>) {
    let req = {
        let mut guard = send_vm.lock().unwrap_or_else(|p| p.into_inner());
        if guard.wants_sweep_preview() {
            guard.begin_sweep_preview();
            guard.sweep_request()
        } else {
            None
        }
    };
    let Some(req) = req else { return };
    let weak = app.as_weak();
    let s = Arc::clone(send_vm);
    door.draft_send(
        req,
        Box::new(move |res| {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = weak.upgrade() else { return };
                let mut guard = s.lock().unwrap_or_else(|p| p.into_inner());
                match res {
                    Ok(draft) => match draft.outputs.iter().find_map(|o| o.value_sats) {
                        // The payment output (a Max draft has exactly one).
                        Some(amount) => {
                            let fee = draft.miner_fee_sats + draft.special_fee_sats.unwrap_or(0);
                            guard.apply_sweep_preview(fee, amount);
                        }
                        // No payment amount (sub-dust refusal shape) —
                        // the fee is unknown again; silent (the same
                        // error surfaces when the user presses Next).
                        None => guard.sweep_preview_failed(),
                    },
                    Err(e) => guard.sweep_preview_refused(&e),
                }
                sync(&app, &mut guard);
            });
        }),
    );
}

/// Start the review flow for a completed form (the app bootstrap's
/// `next-pressed` listener calls this): builds the request, arms the
/// form's in-flight guard, fires `Core::draft_send` through `door` and —
/// when the draft lands — opens the sheet on route 10 (the review) with
/// the form kept intact behind it. Returns `false` while the form isn't
/// complete (Next is disabled anyway — this is the double-send guard).
///
/// P5-FX-009: before building, the custom fee field's CURRENT text is
/// read back from the global and re-validated — the per-edit reports keep
/// the VM in step, but a select-custom that was never typed must not
/// draft at a stale rate, and an invalid rate (0, not a number, over the
/// wallet's maximum) blocks Next with its error line.
///
/// P5-FX-010: `sheet_tx` — the app VM's result channel, when the app VM
/// wires the flow: a landed draft posts `VmResult::SendSheetOpen` so the
/// ROUTER pushes the sheet route on top of the form's (the direct route
/// write in [`apply_plain_draft`] stays as the no-app-VM fallback).
pub fn start_review(
    app: &Rc<App>,
    send_vm: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    door: &Arc<dyn ReviewDoor>,
    sheet_tx: Option<&std::sync::mpsc::Sender<super::VmResult>>,
) -> bool {
    let (req, epoch) = {
        let mut guard = send_vm.lock().unwrap_or_else(|p| p.into_inner());
        if guard.preset() == FeePreset::Custom {
            guard.set_custom_rate(app.global::<SendForm>().get_custom_rate().as_str());
        }
        // P6-V05 (Fable 005): the box is the single source for a typed
        // amount — read it back (as the custom fee is) so the request can
        // never send a number the box does not show.
        if !guard.is_max() {
            let in_box = app.global::<SendForm>().get_amount_value();
            if in_box.as_str() != guard.amount() {
                guard.set_amount(in_box.as_str());
            }
        }
        match guard.build_request() {
            Some(r) => {
                guard.begin_draft();
                // P6-V06: a new send replaces an old "Send again at
                // Priority" offer.
                guard.take_priority_offer();
                // P6-X31-d1 (C1): this Next's send count; its draft lands
                // only while the form has started no other send since.
                (r, guard.send_epoch())
            }
            None => {
                // The form is incomplete (or the custom rate invalid) —
                // sync so the error line and the disabled Next show why.
                sync(app, &mut guard);
                return false;
            }
        }
    };
    // The sheet's base request for a future rebuild: the form's request as
    // sent to Core, recorded synchronously (the headless tests see it
    // without an event loop).
    review
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_request(req.clone());
    let weak = app.as_weak();
    let v = review.clone();
    let s = send_vm.clone();
    let stx = sheet_tx.cloned(); // the door closure is Send: it posts, it may not hold the Rc
    door.draft_send(
        req,
        Box::new(move |res| {
            // P5-FX-010: the sheet's navigation and toasts ride the result
            // channel — a landed draft pushes the sheet route on top of
            // the form's (`SendSheetOpen`, posted by `land_plain_draft`
            // after its send-count check, P6-X31-R C1), a failed draft's
            // message queues; the direct writes in `apply_plain_draft` are
            // skipped (via_channel) so neither shows twice. P6-X47
            // (P6-X31-d2 C2): the failure carries this Next's send count
            // and the pump checks it on the UI thread before it shows, so
            // a stale draft opens nothing and says nothing.
            if let (Err(e), Some(tx)) = (&res, stx.as_ref()) {
                post_draft_failure(tx, epoch, e);
            }
            let _ = slint::invoke_from_event_loop(move || {
                let Some(a) = weak.upgrade() else {
                    return;
                };
                land_plain_draft(&a, &s, &v, stx.as_ref(), epoch, res);
            });
        }),
    );
    true
}

/// P6-V06 (finding 004, the owner, 11-22): the network refused the plain send
/// `refused` for its fee — ask Core for its Priority re-draft
/// (`Core::redraft_at_priority`: a NEW draft over EXACTLY the refused
/// transaction's inputs, same recipient and amount; nothing is sent). The
/// result lands on the UI thread through [`apply_priority_redraft`]: a
/// draft becomes the form's "Send again at Priority (2 sat/vB)" button, a
/// refusal shows no button. `request` is the refused send's (the review's
/// base request).
pub fn request_priority_redraft(
    app: &App,
    send_vm: &Arc<Mutex<SendVm>>,
    door: &Arc<dyn ReviewDoor>,
    refused: DraftId,
    request: SendRequest,
) {
    let weak = app.as_weak();
    let s = send_vm.clone();
    // P6-X31-R (C6): a re-draft that lands after the form started another
    // send is dropped (`SendVm::land_priority_redraft_at`).
    let epoch = send_vm
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .send_epoch();
    door.redraft_at_priority(
        refused,
        Box::new(move |res| {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(a) = weak.upgrade() else {
                    return;
                };
                let mut sg = s.lock().unwrap_or_else(|p| p.into_inner());
                if sg.land_priority_redraft_at(epoch, request, res) {
                    sync(&a, &mut sg);
                }
            });
        }),
    );
}

/// P6-V06 (finding 004): the confirm result that asks Core for a Priority
/// re-draft — the network refused a PLAIN send (not a future, not an asset
/// send) for its fee. Returns the refused send's request (the review's base
/// request) for [`request_priority_redraft`]; `None` for every other
/// outcome (success, a wrong password, any other refusal), so no button.
/// The confirm closure calls it with the result before `finish_confirm`.
#[must_use]
pub fn priority_retry_request(
    review: &ReviewVm,
    res: &Result<Txid, CoreError>,
) -> Option<SendRequest> {
    match res {
        Err(CoreError::BroadcastRejected { fee: true, .. })
            if !review.is_future() && !review.is_asset() =>
        {
            review.request().cloned()
        }
        _ => None,
    }
}

/// Apply a `Core::redraft_at_priority` result on the UI thread (P6-V06) —
/// the body of [`request_priority_redraft`]'s `invoke_from_event_loop`: a
/// landed re-draft shows the offer and its button; a refusal clears it.
pub fn apply_priority_redraft(
    app: &App,
    send_vm: &mut SendVm,
    request: SendRequest,
    res: Result<Draft, CoreError>,
) {
    send_vm.land_priority_redraft(request, res);
    sync(app, send_vm);
}

/// The "Send again at Priority (2 sat/vB)" button (P6-V06): take the offer
/// (single use) and open the review sheet on the re-draft — exactly as a
/// landed Next draft opens it ([`apply_plain_draft`]), with the refused
/// send's request at the Priority rate as the sheet's base request.
/// Nothing is sent here: the user confirms on the sheet as for any send.
/// Returns `false` when there is no offer.
pub fn start_priority_review(
    app: &App,
    send_vm: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    sheet_tx: Option<&std::sync::mpsc::Sender<super::VmResult>>,
) -> bool {
    let mut sg = send_vm.lock().unwrap_or_else(|p| p.into_inner());
    // P6-X31 (fix-check a2 Gemini F1): the button is hidden while a send
    // is out; a press that still gets here opens nothing and keeps the
    // offer for after that send lands.
    if sg.draft_in_flight() {
        sync(app, &mut sg);
        return false;
    }
    let mut rg = review.lock().unwrap_or_else(|p| p.into_inner());
    // P6-X31-d1 (C6): a sheet whose Confirm is out would refuse the
    // re-draft below (`apply_plain_draft`), after the offer was spent and
    // the sheet's request replaced. Not reachable today (the guard above
    // holds while a send is out); checked first so the offer is kept.
    if rg.confirming() {
        drop(rg);
        sync(app, &mut sg);
        return false;
    }
    let Some((draft, request)) = sg.take_priority_offer() else {
        drop(rg);
        sync(app, &mut sg);
        return false;
    };
    sg.begin_draft();
    rg.set_request(request);
    // P6-V06-F1: the sheet keeps the same coins — no "Make this a Future".
    rg.set_same_coins_redraft();
    // P6-X31-R (C1): the sheet opens only over a draft it took.
    let applied = apply_plain_draft(app, &mut sg, &mut rg, Ok(draft), sheet_tx.is_some());
    drop(rg);
    if applied && let Some(tx) = sheet_tx {
        let _ = tx.send(super::VmResult::SendSheetOpen { future: false });
    }
    sync(app, &mut sg);
    applied
}

/// P6-X31-R (C1): a plain (Next) `Core::draft_send` result on the UI thread
/// — the body of [`start_review`]'s event-loop hop (the testing backend
/// never runs that hop; the UI tests call this with the door's result).
/// [`apply_plain_draft`] decides whether the sheet takes the draft; only
/// then is `SendSheetOpen` posted, so the pump never opens the sheet over a
/// draft that was dropped (as [`land_future_build`] does for a rebuild).
/// Returns whether the draft is on the sheet.
///
/// P6-X31-d1 (C1): `epoch` is the form's send count when this Next was
/// pressed ([`SendVm::send_epoch`], read with its `begin_draft`). If the
/// form started another send since (a second Next after a sheet cleanup or
/// a confirm result freed the form, a Priority review, a sheet left while
/// sending) or the wallet locked, this is not the draft the user asked for
/// last: it is dropped (Core's draft expires unused) and nothing else
/// changes. The guard belongs to the later send, which ends it; a lock and
/// a completed send have already ended it.
///
/// A failed draft's message is not posted here: the door's callback posts
/// it with the same count ([`post_draft_failure`]) and the pump checks it.
pub fn land_plain_draft(
    app: &App,
    send_vm: &Mutex<SendVm>,
    review: &Mutex<ReviewVm>,
    sheet_tx: Option<&std::sync::mpsc::Sender<super::VmResult>>,
    epoch: u64,
    res: Result<Draft, CoreError>,
) -> bool {
    let mut sg = send_vm.lock().unwrap_or_else(|p| p.into_inner());
    if sg.send_epoch() != epoch {
        return false;
    }
    let mut rg = review.lock().unwrap_or_else(|p| p.into_inner());
    let was_ok = res.is_ok();
    let applied = apply_plain_draft(app, &mut sg, &mut rg, res, sheet_tx.is_some());
    drop(rg);
    if applied {
        if let Some(tx) = sheet_tx {
            let _ = tx.send(super::VmResult::SendSheetOpen { future: false });
        }
    } else if was_ok {
        // A dropped draft posts nothing, so no pump follows: show the
        // form's own state (Next is back unless a left send is out).
        sync(app, &mut sg);
    }
    applied
}

/// P6-X47 (P6-X31-d2 C2): post a failed Next draft's message, tagged with
/// the send count its Next read (`epoch`). [`super::AppVm::pump_results`]
/// shows it only while the form's count still matches: a draft the form
/// has moved past (a later Next, a lock, an asset send, a finished send)
/// shows no toast and, when it was too large, offers no "Open Input
/// Consolidation" (P6-V26) for a request the user replaced. The check runs
/// on the UI thread, where the toast would show, so a lock that lands
/// between this post and the pump still drops it.
pub fn post_draft_failure(
    tx: &std::sync::mpsc::Sender<super::VmResult>,
    epoch: u64,
    e: &CoreError,
) {
    let _ = tx.send(super::VmResult::SendDraftFailed {
        epoch,
        message: confirm_error_message(e),
        too_large: matches!(e, CoreError::TxTooLarge { .. }),
    });
}

/// Apply a plain (Next) `Core::draft_send` result on the UI thread —
/// the body of [`start_review`]'s `invoke_from_event_loop` (the door
/// callback fires on the command thread; the headless tests call this
/// directly with the door's result). Success opens the sheet on route 10
/// (the review) with the form kept intact behind it; failure un-busies
/// the form and the error rides the toast — the sheet stays closed.
///
/// P5-FX-010: `via_channel` (the closures pass it when the app VM wires
/// the flow): the sheet-open marker / the queued error toast then ride
/// the result channel, so the direct route/toast writes are skipped —
/// otherwise the toast would show twice (direct + queued).
///
/// P6-X31-R (C1): a draft the sheet did not ask for, or cannot take, is
/// DROPPED (Core's draft expires unused): the shared sheet now reviews an
/// asset send (the user pressed the asset form's Send after this Next), its
/// Confirm is out, a rebuild is out, or a send left while it ran is still
/// out. Applied, it would replace the draft under a running Confirm, turn
/// Confirm back on, and a "Wrong password" for the first send would have
/// the retyped password sign this one. The plain form's own guard ends
/// (unless a left send holds it: C2). Returns whether the draft is on the
/// sheet (the caller posts `SendSheetOpen` only then).
pub fn apply_plain_draft(
    app: &App,
    send_vm: &mut SendVm,
    review: &mut ReviewVm,
    res: Result<Draft, CoreError>,
    via_channel: bool,
) -> bool {
    match res {
        Ok(draft) => {
            if review.is_asset()
                || review.confirming()
                || review.building()
                || send_vm.left_send_out()
            {
                send_vm.end_late_draft();
                return false;
            }
            review.set_draft(draft);
            // P6-X76a: "Send a future" — the sheet opens with "Make this a
            // Future" on (the plain draft just reset the expander).
            if send_vm.future_mode() {
                review.want_future();
            }
            sync_review(app, review);
            if !via_channel {
                app.global::<crate::Router>().set_route(10); // Screen::SendReview
            }
            true
        }
        Err(e) => {
            // The form un-busies (retry possible; P6-X31-R C2: not while a
            // left send is out); the error rides the toast — the sheet
            // stays closed.
            send_vm.end_late_draft();
            if !via_channel {
                app.set_toast_ticks(20);
                app.invoke_toast_show(confirm_error_message(&e).into());
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-V30b: the futures "about `<date>`" names the local day of the
    /// estimated instant (100 blocks after 2023-11-14 22:13:20 UTC is
    /// 01:33 UTC on the 15th, still the 14th in New York, UTC−5). P6-V30d:
    /// the zones are jiff's, New York looked up by ID.
    #[test]
    fn about_date_names_the_local_day() {
        let now = 1_700_000_000;
        let blocks = 100 * SECONDS_PER_BLOCK;
        let new_york = crate::vm::format::zone_by_id("America/New_York").expect("tzdb");
        assert_eq!(about_date(now, blocks, &TimeZone::UTC), "Nov 15, 2023");
        assert_eq!(about_date(now, blocks, &new_york), "Nov 14, 2023");
        assert_eq!(
            lock_line(Some(100), None, None, None, now, &new_york),
            "Locked until 100 blocks after the transaction confirms (about Nov 14, 2023 if confirmed now). Can't be spent before."
        );
    }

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

    /// A second valid regtest address (a different key hash from
    /// `REGTEST_ADDR`; its display form is verified against
    /// `Params::REGTEST` in `tests/ui_send_form.rs`).
    const OTHER_REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

    #[test]
    fn apply_picked_validates_like_typing() {
        let m = valid_addr(Chain::Mainnet);
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);

        // A picked contact's address fills the form (P5-B2-F2) — the same
        // validation as typing it: the right-network address is kept.
        vm.apply_picked(r);
        assert_eq!(vm.address(), r);
        assert_eq!(vm.address_error(), "");
        // The same key hash on the wrong chain is rejected exactly like a
        // typed one (the error line does the talking).
        vm.apply_picked(m);
        assert_eq!(vm.address(), "", "an invalid pick is not kept");
        assert!(!vm.address_error().is_empty());
    }

    #[test]
    fn apply_picked_over_a_draft_replaces_only_the_address() {
        let mut vm = SendVm::new(Chain::Regtest);

        // A half-filled draft from the current visit…
        vm.set_address(REGTEST_ADDR);
        vm.set_amount("2");
        vm.set_label("draft");
        vm.set_max(true);
        vm.set_preset(FeePreset::Priority);

        // …meets a pick for another contact: only the address changes
        // (P5-B2-F3 — no reset-on-entry, PLAN §7.2).
        vm.apply_picked(OTHER_REGTEST_ADDR);
        assert_eq!(vm.address(), OTHER_REGTEST_ADDR);
        assert_eq!(vm.address_error(), "");
        assert_eq!(vm.amount(), "2");
        assert_eq!(vm.label(), "draft");
        assert!(vm.is_max());
        assert_eq!(vm.preset(), FeePreset::Priority);
    }

    // ── P6-M10 (FINDINGS M10): the known-address rule + the picker ──

    /// Stacy at `REGTEST_ADDR`, Bob at `OTHER_REGTEST_ADDR` (book order).
    fn book() -> Vec<(Address, String)> {
        vec![
            (
                Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address"),
                "Stacy #1".to_owned(),
            ),
            (
                Address::parse(OTHER_REGTEST_ADDR, &Params::REGTEST).expect("address"),
                "Bob".to_owned(),
            ),
        ]
    }

    #[test]
    fn known_address_fills_an_empty_label() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        assert_eq!(vm.book_label(REGTEST_ADDR), Some("Stacy #1"));
        vm.set_address(REGTEST_ADDR);
        assert_eq!(vm.label(), "Stacy #1");
        assert!(vm.push_label, "sync pushes it into the box");
        // A paste that beat the book's load gets the name on landing.
        let mut late = SendVm::new(Chain::Regtest);
        late.set_address(OTHER_REGTEST_ADDR);
        assert_eq!(late.label(), "");
        late.apply_book(book());
        assert_eq!(late.label(), "Bob");
    }

    #[test]
    fn known_address_never_overwrites_a_typed_label() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        vm.set_label("rent");
        vm.set_address(REGTEST_ADDR);
        assert_eq!(vm.label(), "rent");
        vm.apply_book(book());
        assert_eq!(vm.label(), "rent", "a late landing keeps it too");
        // The user's own edit over a book-filled name makes it theirs.
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        vm.set_address(REGTEST_ADDR);
        vm.set_label("Stacy");
        vm.set_address(OTHER_REGTEST_ADDR);
        assert_eq!(vm.label(), "Stacy");
    }

    #[test]
    fn unknown_address_leaves_the_label_alone() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book()[..1].to_vec()); // Bob is not in this book
        vm.set_address(OTHER_REGTEST_ADDR);
        assert_eq!(vm.label(), "");
        assert!(!vm.push_label);
        vm.set_label("rent");
        vm.set_address(OTHER_REGTEST_ADDR);
        assert_eq!(vm.label(), "rent");
        // An invalid address (the wrong chain) is never "known" either.
        vm.set_address(MAINNET_ADDR);
        assert_eq!(vm.label(), "rent");
        assert_eq!(vm.book_label(MAINNET_ADDR), None);
    }

    #[test]
    fn book_filled_label_follows_the_address() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        vm.set_address(REGTEST_ADDR);
        assert_eq!(vm.label(), "Stacy #1");
        // Another known address replaces the book's name (it was not typed).
        vm.set_address(OTHER_REGTEST_ADDR);
        assert_eq!(vm.label(), "Bob");
        // An address the book doesn't know (here: cleared) drops it — the
        // name belonged to the old address, and the confirm saves the label
        // for the payee.
        vm.set_address("");
        assert_eq!(vm.label(), "");
    }

    #[test]
    fn uri_label_wins_over_the_book() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        vm.set_address(&format!("raptoreum:{REGTEST_ADDR}?label=rent"));
        assert_eq!(vm.label(), "rent");
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        vm.set_address(&format!("raptoreum:{REGTEST_ADDR}?amount=1"));
        assert_eq!(vm.label(), "Stacy #1", "a URI without a label: the book's");
    }

    /// P6-G17 (finding 055(1)): `uri::parse` accepts any case for the
    /// scheme, so `set_address` must route the same way — a QR's
    /// `RAPTOREUM:` link is a payment link, not a 10-character address.
    #[test]
    fn upper_case_payment_link_is_a_link() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(
            vm.set_address(&format!("RAPTOREUM:{REGTEST_ADDR}?amount=1"))
                .is_empty(),
            "an upper-case scheme parses as a link"
        );
        assert_eq!(vm.address(), REGTEST_ADDR, "the link's address is set");
        assert_eq!(vm.amount(), "1", "the link's amount is set");
        assert!(!vm.is_max(), "a link with an amount turns Send all off");
    }

    /// A mixed-case scheme takes the link branch too.
    #[test]
    fn mixed_case_payment_link_is_a_link() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(
            vm.set_address(&format!("Raptoreum:{REGTEST_ADDR}"))
                .is_empty()
        );
        assert_eq!(vm.address(), REGTEST_ADDR, "the link's address is set");
    }

    /// A bare `RAPTOREUM:` names no address: it errors through the link
    /// branch, never panics.
    #[test]
    fn bare_upper_case_prefix_errors_not_panics() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(
            !vm.set_address("RAPTOREUM:").is_empty(),
            "no address in the link"
        );
        assert_eq!(vm.address(), "");
    }

    /// A non-ASCII lookalike is not a link at all: plain address
    /// validation rejects it (no panic).
    #[test]
    fn non_ascii_lookalike_prefix_is_not_a_link() {
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(!vm.set_address("ráptoreum:x").is_empty(), "not an address");
        assert_eq!(vm.address(), "");
    }

    #[test]
    fn picker_rows_search_highlight_and_pick() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_book(book());
        assert!(!vm.book_open());
        vm.toggle_book();
        assert!(vm.book_open());
        assert_eq!(
            vm.book_rows(),
            [
                ("Stacy #1".to_owned(), REGTEST_ADDR.to_owned()),
                ("Bob".to_owned(), OTHER_REGTEST_ADDR.to_owned()),
            ]
        );
        assert!(!vm.book_search_shown(), "two rows fit the picker's screen");
        assert_eq!(vm.book_empty_text(), "");

        // The highlight stops at the ends.
        vm.move_book_sel(1);
        assert_eq!(vm.book_sel(), 1);
        vm.move_book_sel(5);
        assert_eq!(vm.book_sel(), 1);
        vm.move_book_sel(-3);
        assert_eq!(vm.book_sel(), 0);

        // The search matches the name or the address, case-insensitively.
        vm.set_book_query("BO");
        assert_eq!(
            vm.book_rows(),
            [("Bob".to_owned(), OTHER_REGTEST_ADDR.to_owned())]
        );
        vm.set_book_query(&REGTEST_ADDR[..6]);
        assert_eq!(vm.book_rows().len(), 1);
        assert_eq!(vm.book_rows()[0].0, "Stacy #1");
        vm.set_book_query("zzz");
        assert!(vm.book_rows().is_empty());
        assert_eq!(vm.book_empty_text(), "No matches");
        assert!(!vm.choose_book(), "nothing to pick");

        // A pick fills the address and the label (over a typed one: the
        // user chose that contact) and closes the picker.
        vm.set_label("typed");
        vm.set_book_query("bob");
        assert!(vm.choose_book());
        assert_eq!(vm.address(), OTHER_REGTEST_ADDR);
        assert_eq!(vm.label(), "Bob");
        assert!(!vm.book_open());
        assert!(vm.uri_filled, "sync pushes both boxes");

        // Opening again starts over: empty search, first row.
        vm.toggle_book();
        assert_eq!(vm.book_query(), "");
        assert_eq!(vm.book_sel(), 0);
        assert_eq!(vm.book_rows().len(), 2);
        assert!(!vm.pick_book(9), "out of range picks nothing");

        // A book longer than the picker's screen gets the search box; an
        // empty one says so.
        let mut long = book();
        long.extend(book());
        long.push(book()[0].clone());
        vm.apply_book(long);
        assert!(vm.book_search_shown());
        vm.apply_book(Vec::new());
        assert_eq!(vm.book_empty_text(), "No saved addresses yet");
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
        // P6-M4a: the full sentence (it wraps in the screen's error
        // line) — and it is the over-balance kind the offer keys on.
        assert_eq!(
            vm.amount_error(),
            "Not enough funds: the send needs 1.6 RTM but only 1.5 RTM is spendable"
        );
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
        assert_eq!(vm.fiat_rtm_text(), "400,000,000 sats · 4 RTM");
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

        // A price vanishing mid-form disengages fiat — and takes the typed
        // fiat number with it (P6-X39 review C1): "1" was dollars, it must
        // never be read as 1 RTM.
        vm.set_spendable(10 * 100_000_000);
        vm.apply_price(None);
        assert_eq!(vm.mode(), AmountMode::Rtm);
        assert_eq!(vm.amount_error(), "No price available");
        assert_eq!(vm.amount(), "", "the fiat number is gone");
        assert!(vm.push_amount, "sync empties the box once");
        assert!(!vm.can_next(), "nothing to send");
        assert!(
            vm.build_request().is_none(),
            "no request from a fiat number"
        );
        // The price returns, the balance updates: still nothing to send.
        vm.apply_price(Some(FiatPrice {
            price: 0.25,
            currency: "usd".into(),
        }));
        vm.set_spendable(10 * 100_000_000);
        assert_eq!(vm.mode(), AmountMode::Rtm);
        assert_eq!(vm.amount(), "");
        assert!(!vm.can_next(), "the fiat number never became an RTM amount");

        // RTM mode: a vanishing price keeps the typed RTM amount.
        vm.set_amount("2");
        vm.push_amount = false;
        vm.apply_price(None);
        assert_eq!(vm.amount(), "2", "an RTM amount stays");
        assert!(!vm.push_amount);
        assert_eq!(vm.amount_error(), "");
    }

    /// P6-X47 review C1 (money): an RTM number typed first is never read as
    /// fiat. Fiat on empties the box (sync pushes it once), so Fiat off has
    /// nothing to convert and the amount can never come back as a different
    /// number ("250" RTM as "2.5" at $100, or "0.5" as "1000" at $0.0005).
    /// Red before: Fiat on kept "250" and Fiat off rewrote it as "2.5".
    #[test]
    fn an_rtm_amount_never_comes_back_changed_after_fiat_on_and_off() {
        for (p, typed) in [(100.0, "250"), (0.0005, "0.5")] {
            let mut vm = SendVm::new(Chain::Regtest);
            vm.set_address(valid_addr(Chain::Regtest));
            vm.set_spendable(10 * 100_000_000);
            vm.apply_price(Some(FiatPrice {
                price: p,
                currency: "usd".into(),
            }));
            vm.set_amount(typed);
            vm.push_amount = false;
            assert_eq!(vm.set_mode(AmountMode::Fiat), AmountMode::Fiat);
            assert_eq!(vm.amount(), "", "Fiat on empties the RTM number");
            assert!(vm.push_amount, "sync writes the empty box once");
            assert!(vm.build_request().is_none(), "nothing to send");
            vm.push_amount = false;
            assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
            assert_eq!(vm.amount(), "", "nothing came back as RTM");
            assert!(vm.build_request().is_none());
        }
        // An empty box toggles with no push (the existing Fiat-on paths).
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_price(Some(FiatPrice {
            price: 100.0,
            currency: "usd".into(),
        }));
        vm.push_amount = false;
        assert_eq!(vm.set_mode(AmountMode::Fiat), AmountMode::Fiat);
        assert!(!vm.push_amount, "an empty box is left alone");
    }

    /// P6-X47 (P6-X39-d1 C2, money): the Fiat switch turned off BY HAND
    /// with a fiat number typed. The number becomes the RTM amount it stood
    /// for at the form's current price (the same sats Fiat mode would have
    /// sent), or the box empties when it cannot be converted; `sync` pushes
    /// the new text into the box once. "250" is never read as 250 RTM. Red
    /// before: the text stayed "250" under "Amount (RTM)".
    #[test]
    fn turning_fiat_off_by_hand_converts_or_clears_the_typed_amount() {
        let price = |p: f64| {
            Some(FiatPrice {
                price: p,
                currency: "usd".into(),
            })
        };
        let in_fiat = |text: &str| {
            let mut vm = SendVm::new(Chain::Regtest);
            vm.set_address(valid_addr(Chain::Regtest));
            vm.set_spendable(10 * 100_000_000);
            vm.apply_price(price(100.0));
            assert_eq!(vm.set_mode(AmountMode::Fiat), AmountMode::Fiat);
            vm.set_amount(text);
            vm.push_amount = false;
            vm
        };

        // $250 at $100 per RTM: 2.5 RTM, the same sats Fiat mode asked for.
        let mut vm = in_fiat("250");
        let fiat_req = vm.build_request().expect("fiat request").amount;
        assert_eq!(fiat_req, SendAmount::Sats(250_000_000));
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "2.5", "the RTM amount $250 stood for");
        assert!(vm.push_amount, "sync writes it into the box once");
        assert_eq!(vm.amount_error(), "");
        assert_eq!(vm.build_request().expect("rtm request").amount, fiat_req);

        // A many-decimal price: exact to the sat (half up, as Fiat mode).
        let mut vm = in_fiat("1");
        vm.apply_price(price(0.00001234));
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(
            parse_rtm_to_sats(vm.amount()),
            Ok(8_103_727_714_749),
            "{}",
            vm.amount()
        );

        // Text that is not an amount: the box empties.
        let mut vm = in_fiat("12,5");
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "", "nothing to convert: the box empties");
        assert!(vm.push_amount);
        assert!(vm.build_request().is_none());

        // No price at that moment (defensive: `apply_price(None)` already
        // leaves Fiat mode): the box empties.
        let mut vm = in_fiat("250");
        vm.price = None;
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "", "no price: the box empties");
        assert!(vm.push_amount);

        // Send all on: the typed text is converted too (the box shows the
        // sweep until Send all goes off and hands the text back).
        let mut vm = in_fiat("250");
        vm.set_max(true);
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "2.5");
        vm.set_max(false);
        assert_eq!(vm.shown_amount(), "2.5", "Send all off: the RTM amount");

        // An empty box stays empty; RTM → RTM leaves an RTM amount alone.
        let mut vm = in_fiat("");
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "");
        assert!(!vm.push_amount, "nothing to push");
        vm.set_amount("3");
        assert_eq!(vm.set_mode(AmountMode::Rtm), AmountMode::Rtm);
        assert_eq!(vm.amount(), "3", "already RTM: unchanged");
        assert!(!vm.push_amount);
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
        assert_eq!(vm.request_fee_rate(), None, "Minimum → wallet default");
        // P6-UI2a: the caption names the rate (Minimum tags the wallet
        // default — P6-V06, finding 004: Minimum 1 is the default).
        assert_eq!(vm.rate_text(), "Minimum · 1 sat/vB (wallet default)");

        vm.set_preset(FeePreset::Priority);
        assert_eq!(vm.request_fee_rate(), Some(2));
        assert_eq!(vm.rate_text(), "Priority · 2 sat/vB");

        vm.set_preset(FeePreset::Minimum);
        assert_eq!(vm.request_fee_rate(), None);
        vm.set_preset(FeePreset::Priority);

        vm.set_preset(FeePreset::Custom);
        vm.set_custom_rate("7");
        assert_eq!(vm.request_fee_rate(), Some(7));
        assert_eq!(vm.rate_text(), "Custom · 7 sat/vB");
        assert_eq!(vm.set_custom_rate("0"), "Fee must be 1–1000 sat/vB");
        assert_eq!(vm.set_custom_rate("1001"), "Fee must be 1–1000 sat/vB");
        assert_eq!(vm.set_custom_rate("abc"), "Fee must be 1–1000 sat/vB");
        // An unvalidated custom rate has no rate to name — today's caption
        // (the last rate kept, unnamed) so the screen claims nothing.
        assert_eq!(vm.rate_text(), "7 sat/vB");
        assert_eq!(
            vm.request_fee_rate(),
            None,
            "invalid custom = no custom fee"
        );
        vm.set_custom_rate("1000");
        assert_eq!(vm.request_fee_rate(), Some(1000));
        assert_eq!(vm.rate_text(), "Custom · 1000 sat/vB");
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
        vm.set_preset(FeePreset::Priority);
        let req = vm.build_request().expect("request");
        assert_eq!(req.to, Address::parse(r, &Params::REGTEST).expect("addr"));
        assert_eq!(req.amount, SendAmount::Sats(225_000_000));
        assert_eq!(req.label.as_deref(), Some("alice"));
        assert_eq!(req.fee_rate_sats_per_vb, Some(2));
        assert!(req.future.is_none());

        // Minimum → None (wallet default); blank label → None.
        vm.set_preset(FeePreset::Minimum);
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

    // ── ReviewVm (P5-A3-2): what Core drafted, "Make this a Future", confirm ──

    /// A form request the sheet reviews: 2 RTM to the regtest address.
    fn review_vm() -> ReviewVm {
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        let req = form.build_request().expect("request");
        ReviewVm::new(req, Chain::Regtest)
    }

    /// A draft the fake Core hands back: one output to `addr` (plus the
    /// optional special fee and warnings), a fixed 0.0002 RTM miner fee.
    fn fake_draft(
        addr: &str,
        value_sats: u64,
        special: Option<u64>,
        warnings: Vec<String>,
    ) -> Draft {
        let address = Address::parse(addr, &Params::REGTEST).expect("address");
        Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            outputs: vec![rl_core::api::ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(address),
                value_sats: Some(value_sats),
                is_ours: false,
                asset: None,
            }],
            miner_fee_sats: 20_000,
            special_fee_sats: special,
            size_bytes: 226,
            warnings,
            change_index: None,
            asset_change_index: None,
        }
    }

    /// P6-X59 (rc.1 polish item 5, `send-review-future-*`): Core words the
    /// futures-fee line for every future, and regtest has no special fee —
    /// rc.1 showed "this future costs 0 RTM in network fees on top of the
    /// miner fee". The sheet shows the line only for a fee above zero (the
    /// 100 RTM mainnet fee keeps it). Red before: the 0 RTM line showed.
    #[test]
    fn the_future_fee_warning_shows_only_for_a_non_zero_fee() {
        let line = |rtm: u64| {
            format!("this future costs {rtm} RTM in network fees on top of the miner fee")
        };
        let mut vm = review_vm();
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(0),
            vec![line(0), "dust output".to_owned()],
        ));
        assert_eq!(
            vm.warnings(),
            &["dust output".to_string()],
            "a special fee of 0: no futures-fee warning, the others stay"
        );
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(100 * 100_000_000),
            vec![line(100), "dust output".to_owned()],
        ));
        assert_eq!(
            vm.warnings(),
            &[line(100), "dust output".to_string()],
            "a real special fee keeps the warning"
        );
    }

    /// P5-FX-008 (finding 008's repro): pay 1 RTM to the FOREIGN address,
    /// `change_sats` comes back as the change output (the draft's own
    /// `change_index` says which), a 226-sat miner fee — the 1-RTM send
    /// funded by a 5-RTM coin.
    fn change_draft(change_sats: u64) -> Draft {
        let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
        let ours = Address::parse(OTHER_REGTEST_ADDR, &Params::REGTEST).expect("address");
        Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            outputs: vec![
                rl_core::api::ScriptView {
                    script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                    address: Some(address),
                    value_sats: Some(100_000_000),
                    is_ours: false,
                    asset: None,
                },
                rl_core::api::ScriptView {
                    script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                    address: Some(ours),
                    value_sats: Some(change_sats),
                    is_ours: true,
                    asset: None,
                },
            ],
            miner_fee_sats: 226,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: Vec::new(),
            change_index: Some(1),
            asset_change_index: None,
        }
    }

    /// The sheet shows EXACTLY what Core drafted (decision 1): the output
    /// rows, the miner fee, the special fee when present, the total and
    /// every warning line — nothing recomputed.
    #[test]
    fn sheet_texts_show_exactly_the_draft() {
        let mut vm = review_vm();
        assert!(!vm.has_draft());
        assert_eq!(vm.miner_fee_text(), "");
        assert_eq!(vm.total_text(), "");

        let warns = vec!["dust output".to_owned()];
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, Some(30_000), warns));
        assert!(vm.has_draft());
        let rows = vm.outputs();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].address, REGTEST_ADDR);
        assert_eq!(rows[0].amount, "2");
        assert!(!rows[0].is_ours);
        assert_eq!(vm.miner_fee_text(), "0.0002");
        assert_eq!(vm.special_fee_text().as_deref(), Some("0.0003"));
        assert_eq!(vm.total_text(), "2.0005", "outputs + miner + special");
        assert_eq!(vm.warnings(), &["dust output".to_string()]);

        // A plain draft: no special fee row, total without it.
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        assert_eq!(vm.special_fee_text(), None);
        assert_eq!(vm.total_text(), "2.0002");
        assert!(vm.warnings().is_empty());
    }

    /// P6-L8: a Send all's left coins are one line per kind, in order; the
    /// other warnings stay as they are. Its refusal names no coin.
    #[test]
    fn send_all_says_once_per_kind_what_stays() {
        let left = |kind: &str| format!("sweep left one {kind} coin in place on Rx — do this");
        let mut vm = review_vm();
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            None,
            vec![
                left("asset"),
                "dust output".to_owned(),
                left("frozen"),
                left("asset"),
                left("immature+frozen"),
                left("immature"),
                left("future-locked"),
                left("unspendable"),
            ],
        ));
        assert_eq!(
            vm.warnings(),
            [
                LEFT_ASSETS,
                "dust output",
                LEFT_FROZEN,
                LEFT_MATURING,
                LEFT_FUTURES,
                LEFT_OTHER
            ]
        );
        assert_eq!(
            confirm_error_message(&CoreError::Other(format!(
                "no spendable coins to send: {}",
                left("frozen")
            ))),
            NOTHING_TO_SEND
        );
    }

    /// P6-X68 (screenshot review): the sheet's miner-fee row carries the
    /// changed-fee note only when the draft's rate is not the wallet
    /// default (Minimum sends `None`).
    #[test]
    fn fee_note_shows_the_changed_rate() {
        // Minimum (the default): no note — the row stands alone.
        let vm = review_vm();
        assert_eq!(vm.fee_note_text(), "", "Minimum → wallet default");

        // Priority chip: the named preset + its rate.
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        form.set_preset(FeePreset::Priority);
        let vm = ReviewVm::new(form.build_request().expect("request"), Chain::Regtest);
        assert_eq!(vm.fee_note_text(), "Priority · 2 sat/vB");

        // Custom chip with a validated rate: the typed rate.
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        form.set_preset(FeePreset::Custom);
        assert_eq!(form.set_custom_rate("7"), "");
        let vm = ReviewVm::new(form.build_request().expect("request"), Chain::Regtest);
        assert_eq!(vm.fee_note_text(), "Custom · 7 sat/vB");

        // A custom chip with NO valid rate sends the wallet default
        // (request_fee_rate → None): no note either.
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        form.set_preset(FeePreset::Custom);
        assert_ne!(form.set_custom_rate("0"), "");
        assert_eq!(form.request_fee_rate(), None);
    }

    /// P5-FX-008 (finding 008): pay 1 RTM, 4 RTM change, a 226-sat fee —
    /// ONE recipient row and ONE change row, and the total leaving the
    /// wallet is payment + fee, NOT the change (the old total showed
    /// `5.00000226` — the sum of the inputs).
    #[test]
    fn change_row_is_marked_and_the_total_leaves_the_wallet() {
        let mut vm = review_vm();
        vm.set_draft(change_draft(400_000_000));
        let rows = vm.outputs();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].kind, OutputKind::Recipient);
        assert!(!rows[0].is_ours);
        assert_eq!(rows[0].address, REGTEST_ADDR);
        assert_eq!(rows[0].amount, "1");
        assert_eq!(rows[0].unit, "RTM");
        assert_eq!(rows[1].kind, OutputKind::Change);
        assert!(rows[1].is_ours);
        assert_eq!(rows[1].amount, "4");
        assert_eq!(
            rows[1].kind.label(),
            "Change — back to your wallet",
            "the labelled row"
        );
        // 1 RTM + 226 sats — the 4 RTM change stays in the wallet.
        assert_eq!(vm.total_text(), "1.00000226", "payment + fee only");
    }

    /// P5-FX-008: a payment to one of the wallet's own addresses (NOT
    /// change — no `change_index`) rows as "To your own wallet", and the
    /// total leaving is just the fee.
    #[test]
    fn send_to_self_rows_own_wallet_and_only_the_fee_leaves() {
        let mut vm = review_vm();
        let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
        vm.set_draft(Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            outputs: vec![rl_core::api::ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(address),
                value_sats: Some(100_000_000),
                is_ours: true,
                asset: None,
            }],
            miner_fee_sats: 226,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: Vec::new(),
            change_index: None,
            asset_change_index: None,
        });
        let rows = vm.outputs();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].kind, OutputKind::OwnWallet, "ours but NOT change");
        assert_eq!(rows[0].amount, "1");
        assert_eq!(rows[0].kind.label(), "To your own wallet");
        assert_eq!(vm.total_text(), "0.00000226", "only the fee leaves");
    }

    /// P5-FX-008 (031 item 1): a unique-asset row NAMES the asset —
    /// "PFP #5–#9 (5 NFTs)", not "#5–#9 NFT". The asset output pays 0 RTM,
    /// so the total leaving is the fee alone.
    #[test]
    fn unique_asset_row_names_the_asset() {
        let mut vm = review_vm();
        let to = Address::parse(OTHER_REGTEST_ADDR, &Params::REGTEST).expect("address");
        vm.set_asset_request(
            AssetSendRequest {
                to: to.clone(),
                asset_id: "f2a5d8".to_owned(),
                amount: 5 * crate::vm::assets::ASSET_UNIT,
                unique_ids: (5..10).collect(),
                fee_rate_sats_per_vb: None,
            },
            "PFP".to_owned(),
            0,
        );
        let t = rl_core::AssetTransfer {
            asset_id: "f2a5d8".into(),
            is_unique: true,
            unique_id: Some(5),
            amount: 5 * crate::vm::assets::ASSET_UNIT,
        };
        vm.set_draft(Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            outputs: vec![rl_core::api::ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(to),
                value_sats: Some(0),
                is_ours: false,
                asset: Some(t),
            }],
            miner_fee_sats: 226,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: Vec::new(),
            change_index: None,
            asset_change_index: None,
        });
        let rows = vm.outputs();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].kind, OutputKind::Recipient);
        assert_eq!(rows[0].amount, "PFP #5–#9 (5 NFTs)", "the asset named");
        assert_eq!(rows[0].unit, "", "the name rides in the amount");
        assert_eq!(vm.total_text(), "0.00000226", "the fee alone leaves");
    }

    /// Two days = 172,800 s — the card's exact number: the d/h/m trigger
    /// converts to seconds, and the built params carry `lock_time 172800`.
    #[test]
    fn two_days_gives_lock_time_172800() {
        assert_eq!(dhd_to_seconds(2, 0, 0), Ok(172_800));

        let mut vm = review_vm();
        vm.set_future_open(true);
        vm.set_days("2");
        assert_eq!(vm.duration_values().seconds, Some(172_800));
        assert_eq!(vm.required_tier(), LongLockOverride::None);
        assert!(vm.future_ready());
        let p = vm.build_future().expect("ready");
        assert_eq!(p.lock_time, Some(172_800));
        assert_eq!(p.maturity, None);
    }

    /// 0, signs and i32 overflow are refused in the form (decision 2):
    /// the field error line says why and the expander is not ready.
    #[test]
    fn zero_negative_and_overflow_are_refused_in_the_form() {
        assert_eq!(parse_duration_field(""), Ok(None), "empty = unset");
        assert_eq!(parse_duration_field("7"), Ok(Some(7)));
        assert!(parse_duration_field("0").is_err(), "zero");
        assert!(parse_duration_field("-5").is_err(), "negative");
        assert!(parse_duration_field("+5").is_err(), "signed");
        assert!(parse_duration_field("99999999999").is_err(), "overflow");
        assert_eq!(dhd_to_seconds(0, 0, 0), Err("Enter a duration".into()));

        let mut vm = review_vm();
        vm.set_future_open(true);
        vm.set_blocks("0");
        assert_eq!(vm.future_error(), "Blocks: Must be more than zero");
        assert!(!vm.future_ready());
        assert_eq!(vm.build_future(), None);

        vm.set_blocks("abc");
        assert_eq!(vm.future_error(), "Blocks: Digits only");
        // Field errors report first in block→minute order: clear blocks
        // before the Days overflow can be reported.
        vm.set_blocks("");
        vm.set_days("99999999999");
        assert!(
            vm.future_error().starts_with("Days"),
            "overflow field: {}",
            vm.future_error()
        );
    }

    /// Over one year needs the "I understand" ack (P4F-1 `OverOneYear`);
    /// exactly-at stays in the lower tier (Core's `long_lock_needed`).
    #[test]
    fn over_a_year_needs_the_ack() {
        let mut vm = review_vm();
        vm.set_future_open(true);
        vm.set_blocks("262800"); // exactly one year → no ack
        assert_eq!(vm.required_tier(), LongLockOverride::None);
        assert!(vm.future_ready());

        vm.set_blocks("262801"); // strictly over → ack required
        assert_eq!(vm.required_tier(), LongLockOverride::OverOneYear);
        assert!(!vm.future_ready());
        assert!(vm.future_error().contains("Over one year"));
        assert_eq!(vm.build_future(), None, "not ready → nothing built");

        vm.set_ack_one_year(true);
        assert_eq!(vm.future_error(), "");
        assert!(vm.future_ready());
        let p = vm.build_future().expect("ready");
        assert_eq!(p.maturity, Some(262_801));
        assert_eq!(p.long_lock, LongLockOverride::OverOneYear);
        assert!(!p.updatable_by_destination);
    }

    /// Over ten years needs BOTH acks (the tiers stack, P4F-1).
    #[test]
    fn over_ten_years_needs_both_acks() {
        let mut vm = review_vm();
        vm.set_future_open(true);
        vm.set_blocks("2628001");
        assert_eq!(vm.required_tier(), LongLockOverride::OverTenYears);
        assert!(!vm.future_ready());
        vm.set_ack_one_year(true); // one ack alone is not enough
        assert!(!vm.future_ready());
        assert!(vm.future_error().contains("Over ten years"));
        vm.set_ack_ten_years(true);
        assert!(vm.future_ready());
        assert_eq!(
            vm.build_future().expect("ready").long_lock,
            LongLockOverride::OverTenYears
        );
    }

    /// The decision-2 sentence: "Locked until N blocks / D days after the
    /// transaction confirms (about `<date>` if confirmed now). Can't be
    /// spent before." — with both triggers, the EARLIER one dates it.
    #[test]
    fn lock_line_states_the_decision_sentence() {
        let now = 1_700_000_000i64; // 2023-11-14 22:13:20 UTC
        let mut vm = review_vm();
        vm.set_now(now);
        vm.set_future_open(true);
        vm.set_days("2");
        let line = vm.lock_line_text();
        assert!(
            line.starts_with("Locked until 2 days after the transaction confirms"),
            "{line}"
        );
        assert!(
            line.contains("(about Nov 16, 2023 if confirmed now)"),
            "{line}"
        );
        assert!(line.ends_with("Can't be spent before."), "{line}");

        // Both triggers: "N blocks or D days", dated by the earlier one.
        vm.set_blocks("5"); // 5 blocks = 600 s < 2 days
        let line = vm.lock_line_text();
        assert!(
            line.starts_with("Locked until 5 blocks or 2 days after the transaction confirms"),
            "{line}"
        );
        assert!(
            line.contains("(about Nov 14, 2023 if confirmed now)"),
            "{line}"
        );

        // No trigger → no line.
        let mut v2 = review_vm();
        v2.set_now(now);
        v2.set_future_open(true);
        assert_eq!(v2.lock_line_text(), "");
    }

    /// A future draft pre-fills the expander (maturity verbatim, seconds
    /// decomposed to d/h/m) and shows the lock line from the DRAFT's
    /// params, not the expander's.
    #[test]
    fn future_draft_prefills_the_expander() {
        let mut vm = review_vm();
        // Fire the rebuild: 100 blocks + 2 days = the pending params.
        vm.set_blocks("100");
        vm.set_days("2");
        vm.begin_future_build();
        // The rebuild result lands: the expander pre-fills from the
        // pending params and the sheet opens on the future review.
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(30_000),
            Vec::new(),
        ));
        assert!(vm.is_future());
        assert!(vm.future_open());
        assert_eq!(vm.blocks_text(), "100");
        assert_eq!(vm.days_text(), "2");
        assert_eq!(vm.hours_text(), "");
        assert_eq!(vm.minutes_text(), "");
        assert!(
            vm.lock_line_text()
                .starts_with("Locked until 100 blocks or 2 days after")
        );

        // A plain draft: the expander resets and the lock line is gone.
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        assert!(!vm.is_future());
        assert_eq!(vm.blocks_text(), "");
        assert_eq!(vm.lock_line_text(), "");
        assert!(!vm.future_open());
    }

    /// Confirm lifecycle (decisions 3 + 4): the busy state is the
    /// double-submit gate; a wrong password keeps the sheet open with the
    /// error; success records the txid.
    #[test]
    fn confirm_lifecycle_is_the_double_submit_guard() {
        let mut vm = review_vm();
        assert!(!vm.can_confirm(), "no draft yet");
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        assert!(vm.can_confirm());

        vm.begin_confirm();
        assert!(vm.confirming());
        assert!(!vm.can_confirm(), "in flight → no second confirm");
        vm.finish_confirm_err(&CoreError::WrongPassword);
        assert!(!vm.confirming());
        assert_eq!(vm.confirm_error(), "Wrong password");
        assert!(vm.has_draft(), "the sheet stays open");
        assert!(vm.can_confirm(), "retry possible");

        vm.begin_confirm();
        let txid = Txid::of(&[7]);
        vm.finish_confirm_ok(txid);
        assert_eq!(vm.txid_text(), txid.to_string());
        assert!(!vm.can_confirm(), "a result is in — confirm stays off");
    }

    /// A failed future rebuild un-busies Build and shows the error; the
    /// sheet keeps the current draft.
    #[test]
    fn future_build_failure_keeps_the_draft() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);
        vm.set_blocks("1000");
        assert!(vm.begin_future_build().is_some());
        assert!(vm.building());
        vm.future_build_error(&CoreError::WalletLocked);
        assert!(!vm.building());
        assert_eq!(vm.future_error(), "The wallet is locked — unlock it first");
        assert!(vm.has_draft());
        // The error line stays until the next edit; re-typing a valid
        // value clears it and revalidates — the retry builds the same
        // params.
        vm.set_blocks("1000");
        assert_eq!(vm.future_error(), "");
        assert_eq!(
            vm.build_future(),
            Some(future_params(Some(1000), None, LongLockOverride::None)),
            "the retry builds the same params"
        );
    }

    /// P6-X21 (delta review a5 GPT-2 F1): Confirm signs the HELD draft, so
    /// it waits while the open expander shows terms that draft does not
    /// carry — typed and not built yet, or left behind by a failed rebuild.
    /// A plain draft under typed terms shows their lock line; the old future
    /// under edited terms would go out with its old terms. Confirm comes back
    /// when the shown terms are the draft's again (switch off over a plain
    /// draft, terms put back) or a rebuilt draft lands. Red before P6-X21:
    /// `can_confirm` was true at every "Confirm stays off" step. P6-X53: the
    /// switch off over a future draft keeps Confirm off.
    #[test]
    fn confirm_waits_while_the_shown_terms_are_not_the_drafts() {
        // A plain draft; terms typed, a rebuild that fails.
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        assert!(vm.can_confirm());
        vm.set_future_open(true);
        assert!(vm.can_confirm(), "the switch alone shows no terms");
        vm.set_blocks("1000");
        assert!(!vm.lock_line_text().is_empty(), "the sheet shows a lock");
        assert!(!vm.can_confirm(), "typed, not built: Confirm stays off");
        assert!(vm.begin_future_build().is_some());
        vm.future_build_error(&CoreError::WalletLocked);
        assert!(!vm.building());
        assert!(vm.has_draft(), "the sheet keeps the plain draft");
        assert!(!vm.can_confirm(), "a failed rebuild: Confirm stays off");
        // Switch off: no lock shown, the plain draft is what Confirm sends.
        vm.set_future_open(false);
        assert_eq!(vm.lock_line_text(), "");
        assert!(vm.can_confirm(), "the switch off: the plain draft again");

        // A future draft (100 blocks); its terms edited, a rebuild that
        // fails.
        let mut vm = review_vm();
        // A fixed clock: the lock line carries "(about <date> …)", and the
        // two reads below must not straddle a midnight (P6-X53 review C4).
        vm.set_now(1_700_000_000);
        vm.set_blocks("100");
        assert!(vm.begin_future_build().is_some());
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(30_000),
            Vec::new(),
        ));
        assert!(vm.is_future());
        assert!(vm.can_confirm(), "the built future, its own terms shown");
        // P6-X53 (fix-check T6a, a5 Fable F1): the switch off over the built
        // future does not make it a plain send. Confirm waits; the line keeps
        // the future's own terms and says why. Red before P6-X53:
        // `can_confirm` was true here, and Confirm sent the future.
        let terms = vm.lock_line_text();
        assert!(!terms.is_empty(), "the future's own lock line");
        vm.set_future_open(false);
        assert!(vm.is_future(), "the held draft is still the future");
        assert!(
            !vm.can_confirm(),
            "the switch off over a future: Confirm stays off"
        );
        assert_eq!(
            vm.lock_line_text(),
            format!("{terms} {}", ReviewVm::FUTURE_SWITCH_OFF_NOTE),
            "the real terms stay, the note is appended"
        );
        vm.set_future_open(true);
        assert!(
            vm.can_confirm(),
            "the switch back on: the built future again"
        );
        assert_eq!(vm.lock_line_text(), terms);
        vm.set_blocks("200");
        assert!(!vm.can_confirm(), "edited, not built: Confirm stays off");
        assert!(vm.begin_future_build().is_some());
        vm.future_build_error(&CoreError::WalletLocked);
        assert!(!vm.can_confirm(), "a failed rebuild: Confirm stays off");
        // P6-X53: nor does the switch off after a failed rebuild send the old
        // future.
        vm.set_future_open(false);
        assert!(
            !vm.can_confirm(),
            "the switch off: the old future stays held"
        );
        vm.set_future_open(true);
        assert!(
            !vm.can_confirm(),
            "the edited terms are back, still unbuilt"
        );
        vm.set_blocks("100");
        assert!(vm.can_confirm(), "the draft's own terms again");
        // A time trigger built from days round-trips too.
        vm.set_blocks("");
        vm.set_days("2");
        assert!(vm.begin_future_build().is_some());
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(30_000),
            Vec::new(),
        ));
        assert_eq!(vm.days_text(), "2");
        assert!(vm.can_confirm(), "the rebuilt future: Confirm is back");
    }

    /// P6-X21-R (money): Build starts nothing while a confirm is out, or
    /// after it sent. A rebuilt draft would land as a fresh sheet with
    /// Confirm on beside the send Core still holds (paid twice). A refusal
    /// the sheet keeps gives Build back. Red without the `confirming` check
    /// in `begin_future_build`: the first `is_none` fails.
    #[test]
    fn build_waits_while_a_confirm_is_out() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.begin_confirm();
        vm.set_future_open(true);
        vm.set_blocks("100");
        assert!(vm.future_ready(), "the terms themselves are fine");
        assert!(
            vm.begin_future_build().is_none(),
            "no rebuild while sending"
        );
        assert!(!vm.building());
        assert!(vm.confirming(), "the confirm is untouched");
        vm.finish_confirm_err(&CoreError::WrongPassword);
        assert!(
            vm.begin_future_build().is_some(),
            "a kept refusal: Build is back"
        );

        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.begin_confirm();
        vm.finish_confirm_ok(Txid::of(&[7]));
        vm.set_future_open(true);
        vm.set_blocks("100");
        assert!(
            vm.begin_future_build().is_none(),
            "sent: nothing to rebuild"
        );
    }

    /// P6-X31 (fix-check a2 Fable F1): a rebuild's result is tied to its
    /// press. Cancel (also Escape, Home and the lock, which cancel), a new
    /// request and any landed draft make the ticket stale, so a late result
    /// is dropped. Red without the ticket: nothing tells a stale result
    /// from the awaited one.
    #[test]
    fn a_rebuild_ticket_goes_stale_on_cancel_request_or_another_draft() {
        let ready = |vm: &mut ReviewVm| {
            vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
            vm.set_future_open(true);
            vm.set_blocks("100");
            assert!(vm.begin_future_build().is_some(), "the rebuild starts");
            let t = vm.build_ticket();
            assert!(vm.awaits_build(t), "its own result is awaited");
            t
        };
        let mut vm = review_vm();
        let t = ready(&mut vm);
        vm.cancel();
        assert!(!vm.awaits_build(t), "Cancel: the result is stale");
        assert!(!vm.building());

        let t = ready(&mut vm);
        let req = review_vm().request().cloned().expect("a request");
        vm.set_request(req);
        assert!(!vm.awaits_build(t), "a new request: stale");

        let t = ready(&mut vm);
        vm.set_draft(fake_draft(REGTEST_ADDR, 100_000_000, None, Vec::new()));
        assert!(!vm.awaits_build(t), "another draft landed: stale");
        assert!(!vm.building());
    }

    /// P6-X31 (fix-check a2 GPT F1): open terms that hold no valid value
    /// keep Confirm and Build off and say why. They parsed to "no trigger",
    /// which matched the plain draft, so Confirm sent a plain payment. An
    /// open, empty expander still confirms the held draft. Red without the
    /// `expander_error` check in `terms_unbuilt`.
    #[test]
    fn invalid_terms_keep_confirm_and_build_off() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);
        assert!(vm.can_confirm(), "open and empty: the held draft confirms");
        type FieldSetter = fn(&mut ReviewVm, &str);
        let cases: [(FieldSetter, &str, String); 4] = [
            (
                ReviewVm::set_blocks,
                "0",
                "Blocks: Must be more than zero".into(),
            ),
            (ReviewVm::set_hours, "1x", "Hours: Digits only".into()),
            // 30000 days is past i32 seconds: each field parses, the sum
            // does not (it used to drop out with no line at all).
            (ReviewVm::set_days, "30000", "Duration is too large".into()),
            (
                ReviewVm::set_minutes,
                "99999999999",
                format!("Minutes: {}", messages::NUMBER_TOO_LARGE),
            ),
        ];
        for (set, text, line) in cases {
            set(&mut vm, text);
            assert!(vm.terms_unbuilt(), "{text:?}: unbuilt terms");
            assert!(!vm.can_confirm(), "{text:?}: Confirm off");
            assert!(!vm.can_build(), "{text:?}: Build off");
            assert_eq!(vm.future_error(), line, "{text:?}: the line says why");
            set(&mut vm, "");
            assert!(vm.can_confirm(), "{text:?} cleared: Confirm is back");
        }
    }

    /// P6-X76a (the owner's rc.1 notes: "if I want to go back to just 5
    /// blocks and no time, it gets stuck telling me Hours: must be more
    /// than zero"): a 0 beside a set trigger is "not this one", never an
    /// error — blocks only, time only, a zero day beside an hour. Only
    /// boxes that hold nothing but zeros (no trigger at all) or a negative
    /// value are errors. Red before: "5 blocks, 0 hours" said "Hours: Must
    /// be more than zero" and built nothing.
    #[test]
    fn a_zero_beside_a_set_trigger_is_not_this_one() {
        let terms = |vm: &ReviewVm| vm.build_future().map(|p| (p.maturity, p.lock_time));
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);

        vm.set_blocks("5");
        vm.set_hours("1");
        assert_eq!(terms(&vm), Some((Some(5), Some(3_600))), "both");
        vm.set_hours("0");
        assert_eq!(vm.future_error(), "", "5 blocks, 0 hours: no line");
        assert!(vm.can_build(), "5 blocks, 0 hours: Build is on");
        assert_eq!(terms(&vm), Some((Some(5), None)), "blocks only");
        vm.set_hours("");
        assert_eq!(vm.future_error(), "");
        assert_eq!(terms(&vm), Some((Some(5), None)), "hours cleared");

        // The reverse: a 0 in blocks beside a time.
        vm.set_blocks("0");
        vm.set_hours("1");
        assert_eq!(vm.future_error(), "", "0 blocks, 1 hour: no line");
        assert_eq!(terms(&vm), Some((None, Some(3_600))), "time only");
        vm.set_days("0");
        assert_eq!(
            terms(&vm),
            Some((None, Some(3_600))),
            "a zero day adds nothing"
        );
        vm.set_days("1");
        vm.set_hours("0");
        assert_eq!(terms(&vm), Some((None, Some(86_400))), "1 day, 0 hours");

        // Zeros only: no trigger — the first typed box says why.
        vm.set_days("0");
        assert_eq!(vm.future_error(), "Blocks: Must be more than zero");
        assert!(!vm.can_build(), "zeros only: Build off");
        assert!(!vm.can_confirm(), "zeros only: Confirm off");
        vm.set_blocks("");
        assert_eq!(vm.future_error(), "Days: Must be more than zero");

        // A negative value stays an error, even beside a set trigger.
        vm.set_days("");
        vm.set_blocks("5");
        vm.set_hours("-1");
        assert_eq!(vm.future_error(), "Hours: Digits only");
        assert!(!vm.can_build(), "a negative value: Build off");

        // Every box empty again: no trigger, no line (the held draft).
        vm.set_blocks("");
        vm.set_hours("");
        assert_eq!(vm.future_error(), "");
        assert!(vm.can_confirm(), "open and empty: the held draft confirms");
    }

    /// P6-X76a: Core 458a069 unlocks a future at WHICHEVER trigger comes
    /// first (`validateFutureCoin`, consensus/tx_verify.cpp:109-111,
    /// `canSpend = isBlockMature || isTimeMature`); the lock line says so
    /// when both are set, and a zero box never shows as "0 hours". Red
    /// before: the both-triggers line had no "whichever comes first".
    #[test]
    fn the_lock_line_says_whichever_comes_first() {
        let now = 1_700_000_000i64; // 2023-11-14 22:13:20 UTC
        let mut vm = review_vm();
        vm.set_now(now);
        vm.set_future_open(true);
        vm.set_days("2");
        assert_eq!(
            vm.lock_line_text(),
            "Locked until 2 days after the transaction confirms \
             (about Nov 16, 2023 if confirmed now). Can't be spent before."
        );
        vm.set_blocks("5");
        vm.set_hours("0");
        assert_eq!(
            vm.lock_line_text(),
            "Locked until 5 blocks or 2 days after the transaction confirms, \
             whichever comes first (about Nov 14, 2023 if confirmed now). \
             Can't be spent before."
        );
    }

    /// P6-X76a: a sheet from "Send a future" opens with "Make this a
    /// Future" on, and Confirm waits for built terms (no plain send while
    /// the switch is on); switched off, the held plain draft confirms. A
    /// new plain draft (or Cancel) ends it: the X31 rule (open and empty
    /// confirms the held draft) holds again. Red before: no `want_future`.
    #[test]
    fn a_sheet_from_send_a_future_waits_for_terms() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.want_future();
        assert!(vm.future_open(), "the switch is on");
        assert_eq!(vm.future_error(), "", "empty boxes: no line yet");
        assert!(vm.terms_unbuilt(), "no terms: no plain send");
        assert!(!vm.can_confirm(), "Confirm waits for terms");
        vm.set_blocks("5");
        assert!(vm.can_build(), "5 blocks: Build is on");
        assert!(!vm.can_confirm(), "terms typed, not built");
        vm.set_blocks("");

        vm.set_future_open(false);
        assert!(vm.can_confirm(), "switch off: the plain draft confirms");
        vm.set_future_open(true);
        assert!(!vm.can_confirm(), "switch on again: still a future send");

        // A new plain draft resets the sheet: open and empty confirms.
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);
        assert!(vm.can_confirm(), "a plain sheet again");
    }

    /// P6-X76a: the form as a future send turns Send all and Fee included
    /// off and keeps them off (Core builds no future with the fee taken out
    /// of the amount), offers no "Send all instead", and the plain form
    /// has them back. Red before: no `set_future_mode`.
    #[test]
    fn a_future_send_form_has_no_send_all_or_fee_included() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);
        vm.set_amount("1");
        vm.set_max(true);

        vm.set_future_mode(true);
        assert!(vm.future_mode());
        assert!(!vm.is_max(), "Send all goes off");
        assert_eq!(vm.amount(), "1", "the typed amount is back");
        vm.set_max(true);
        assert!(!vm.is_max(), "no Send all for a future send");
        vm.set_fee_included(true);
        assert!(!vm.is_fee_included(), "no Fee included for a future send");
        vm.set_amount("5.00000384");
        assert!(!vm.amount_error().is_empty(), "over the balance");
        assert!(!vm.offer_send_all(), "no Send all to offer");

        vm.set_future_mode(false);
        assert!(vm.offer_send_all(), "the plain form offers it again");
        vm.set_fee_included(true);
        assert!(vm.is_fee_included(), "the plain form has Fee included");
        vm.set_fee_included(false);
        vm.set_max(true);
        assert!(vm.is_max(), "the plain form has Send all");

        // Fee included on, then the future send: it goes off.
        vm.set_max(false);
        vm.set_amount("1");
        vm.set_fee_included(true);
        vm.set_future_mode(true);
        assert!(!vm.is_fee_included(), "Fee included goes off");
    }

    /// P6-X21-R (delta wave 4, a1 Gemini F5): a sheet with no base request
    /// starts no future build, so `building` cannot stick (no result would
    /// come to clear it, and Confirm waits on `building`). Red without the
    /// request check in `begin_future_request`: `building` stays true.
    #[test]
    fn a_sheet_without_a_base_request_starts_no_future_build() {
        let mut vm = review_vm();
        let to = Address::parse(OTHER_REGTEST_ADDR, &Params::REGTEST).expect("address");
        vm.set_asset_request(
            AssetSendRequest {
                to,
                asset_id: "f2a5d8".to_owned(),
                amount: crate::vm::assets::ASSET_UNIT,
                unique_ids: Vec::new(),
                fee_rate_sats_per_vb: None,
            },
            "GAM".to_owned(),
            0,
        );
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);
        vm.set_blocks("100");
        assert!(vm.begin_future_request().is_none(), "no base request");
        assert!(!vm.building(), "nothing started, nothing stuck");

        let mut vm = review_vm();
        vm.set_blocks("100");
        let req = vm.begin_future_request().expect("a base request");
        assert_eq!(req.future.and_then(|f| f.maturity), Some(100));
        assert!(vm.building());
    }

    /// P6-V06-F1: a same-coins Priority re-draft never rebuilds into a
    /// future (the belt under the hidden expander); Next's `set_request`
    /// and Cancel clear the mark. Red: without the `same_coins` check in
    /// `begin_future_build` the first assert fails.
    #[test]
    fn a_same_coins_redraft_never_builds_a_future() {
        let mut vm = review_vm();
        let req = vm.request().cloned().expect("request");
        vm.set_same_coins_redraft();
        vm.set_draft(fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new()));
        vm.set_future_open(true);
        vm.set_blocks("1000");
        assert!(
            vm.begin_future_build().is_none(),
            "no future on the same coins"
        );
        assert!(!vm.building());
        vm.set_request(req);
        assert!(!vm.is_same_coins_redraft(), "Next clears the mark");
        assert!(vm.begin_future_build().is_some(), "a plain review builds");
        vm.set_same_coins_redraft();
        vm.cancel();
        assert!(!vm.is_same_coins_redraft(), "Cancel clears the mark");
    }

    /// P6-V06-F1: a confirm's `UnknownDraft` drops a waiting Priority
    /// offer, as a lock does; other failures leave it. Red: without
    /// `confirm_failed`'s arm (or `on_lock`'s line) the offer survives.
    #[test]
    fn unknown_draft_and_lock_drop_the_priority_offer() {
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        let req = form.build_request().expect("request");
        let draft = fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new());
        form.land_priority_redraft(req.clone(), Ok(draft.clone()));
        form.confirm_failed(&CoreError::WrongPassword);
        assert!(form.priority_offer_shown(), "a wrong password keeps it");
        form.confirm_failed(&CoreError::UnknownDraft);
        assert!(!form.priority_offer_shown(), "UnknownDraft drops it");
        form.land_priority_redraft(req, Ok(draft));
        form.on_lock();
        assert!(!form.priority_offer_shown(), "a lock drops it");
    }

    /// P6-X31-R (C6): a Priority re-draft asked before the form started
    /// another send lands stale and leaves no offer; one asked since lands.
    /// Red without the epoch check: the old re-draft set the offer again
    /// after the later send had completed.
    #[test]
    fn a_priority_redraft_older_than_the_last_send_is_dropped() {
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        let req = form.build_request().expect("request");
        let draft = fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new());
        let asked = form.send_epoch();
        form.begin_draft(); // a later Next ...
        form.end_draft(); // ... whose send completed
        assert!(
            !form.land_priority_redraft_at(asked, req.clone(), Ok(draft.clone())),
            "the old re-draft is dropped"
        );
        assert!(!form.priority_offer_shown(), "no offer for the older send");
        let asked = form.send_epoch();
        assert!(form.land_priority_redraft_at(asked, req, Ok(draft)));
        assert!(form.priority_offer_shown(), "a current re-draft is offered");
    }

    /// P6-X31-d1 (C5): a lock and a completed send move the send count on,
    /// so a Priority re-draft asked before either lands stale and leaves no
    /// offer. Red without the two bumps: the old re-draft set the offer
    /// again (after a lock, for a draft Core has dropped).
    #[test]
    fn a_lock_or_a_completed_send_drops_an_older_priority_redraft() {
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_amount("2");
        let req = form.build_request().expect("request");
        let draft = fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new());
        let asked = form.send_epoch();
        form.on_lock();
        assert!(
            !form.land_priority_redraft_at(asked, req.clone(), Ok(draft.clone())),
            "a re-draft asked before the lock is dropped"
        );
        assert!(!form.priority_offer_shown(), "no offer after the lock");
        let asked = form.send_epoch();
        form.send_confirmed();
        assert!(
            !form.land_priority_redraft_at(asked, req, Ok(draft)),
            "a re-draft asked before a completed send is dropped"
        );
        assert!(!form.priority_offer_shown(), "no offer for the older send");
    }

    /// P6-X31-d1 (C5 with C1): a lock ends the guard of a Next draft that
    /// is still out (the draft is stale by its send count and would free
    /// nothing when it lands), but never the hold of a send left on its
    /// sheet. Red without `end_late_draft` in `on_lock`: Next stayed off
    /// for good after the unlock.
    #[test]
    fn a_lock_frees_a_draft_guard_but_not_a_left_send() {
        let mut form = SendVm::new(Chain::Regtest);
        form.begin_draft();
        let asked = form.send_epoch();
        form.on_lock();
        assert_ne!(form.send_epoch(), asked, "the draft out is stale");
        assert!(!form.draft_in_flight(), "Next works after the unlock");
        form.hold_for_left_send();
        form.on_lock();
        assert!(form.draft_in_flight(), "held by the left send");
    }

    /// P6-X31-R (C2): a late draft's end frees the form, except while a
    /// send left on its sheet is out; that send's own end frees it.
    #[test]
    fn a_late_draft_never_frees_a_form_held_by_a_left_send() {
        let mut form = SendVm::new(Chain::Regtest);
        form.begin_draft();
        form.end_late_draft();
        assert!(!form.draft_in_flight(), "no left send: the form is free");
        form.hold_for_left_send();
        form.end_late_draft();
        assert!(form.draft_in_flight(), "held by the left send");
        form.end_draft();
        assert!(!form.draft_in_flight() && !form.left_send_out());
    }

    /// Cancel drops the draft: everything resets (decision 3).
    #[test]
    fn cancel_drops_the_draft_and_resets() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            Some(1),
            vec!["w".into()],
        ));
        vm.set_future_open(true);
        vm.set_blocks("10");
        vm.begin_confirm();
        vm.cancel();
        assert!(!vm.has_draft());
        assert!(!vm.can_confirm());
        assert!(!vm.future_open());
        assert_eq!(vm.blocks_text(), "");
        assert!(!vm.confirming());
        assert_eq!(vm.confirm_error(), "");
        assert_eq!(vm.txid_text(), "");
    }

    // ------------------------------------------------------------------
    // P6-M4a — the Send-all preview (FINDINGS M4/M11)
    // ------------------------------------------------------------------

    /// The preview amount is spendable − fee; the box text and the fee +
    /// total line render from it; pending shows "…".
    #[test]
    fn sweep_preview_amount_is_spendable_minus_fee() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);
        vm.set_max(true);

        // Pending: no preview landed yet.
        assert_eq!(vm.sweep_amount_text(), "");
        assert_eq!(vm.shown_amount(), "", "the box shows its … placeholder");
        assert_eq!(vm.sweep_fee_text(), "… RTM");
        assert_eq!(vm.sweep_total_text(), "5 RTM");

        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert_eq!(vm.sweep_fee_sats(), Some(3_840));
        assert_eq!(vm.sweep_amount_sats(), Some(499_996_160));
        assert_eq!(vm.sweep_amount_text(), "4.9999616");
        assert_eq!(vm.shown_amount(), "4.9999616");
        assert_eq!(vm.sweep_fee_text(), "0.0000384 RTM");
        assert_eq!(
            vm.sweep_total_text(),
            "5 RTM",
            "the total IS the spendable balance (M11)"
        );
    }

    /// P6-V05 (Fable 033a): the Fee and Total rows, Available and the box
    /// for a large sweep — the rows group thousands like Home; the box
    /// text stays parseable (no ",").
    #[test]
    fn sweep_rows_group_thousands_and_the_box_stays_parseable() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(REGTEST_ADDR);
        vm.set_spendable(123_456_750_000_000); // 1,234,567.5 RTM
        vm.set_max(true);
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 123_456_749_996_160);
        assert_eq!(vm.spendable_text(), "1,234,567.5");
        assert_eq!(vm.sweep_total_text(), "1,234,567.5 RTM");
        assert_eq!(vm.sweep_fee_text(), "0.0000384 RTM");
        assert_eq!(vm.shown_amount(), "1234567.4999616");
        assert_eq!(
            parse_rtm_to_sats(&vm.shown_amount()),
            Ok(123_456_749_996_160)
        );
    }

    /// P6-V05 (Fable 033a): the funds error groups both numbers, on the
    /// form and in Core's refusal.
    #[test]
    fn funds_errors_group_both_numbers() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(REGTEST_ADDR);
        vm.set_spendable(100_000_000_000); // 1,000 RTM
        vm.set_amount("1000000.5");
        assert_eq!(
            vm.amount_error(),
            "Not enough funds: the send needs 1,000,000.5 RTM but only 1,000 RTM is spendable"
        );
        assert_eq!(
            confirm_error_message(&CoreError::InsufficientFunds {
                required_sats: 100_000_050_000_000,
                available_sats: 100_000_000_000,
            }),
            "Not enough funds: the send needs 1,000,000.5 RTM but only 1,000 RTM is spendable"
        );
    }

    /// P6-X77 (the owner, 11-27): a first scan still running — the send
    /// form's words are Core's own sentence, verbatim (the same Display
    /// text; the toast shows it before any review sheet).
    #[test]
    fn first_scan_pending_says_the_same_words_as_core() {
        assert_eq!(
            confirm_error_message(&CoreError::FirstScanPending),
            "The wallet is still syncing. You can send once it is synced."
        );
        // The same sentence Core itself prints (the CLI shows that
        // Display text through its error fallback).
        assert_eq!(
            CoreError::FirstScanPending.to_string(),
            "The wallet is still syncing. You can send once it is synced."
        );
        // P6-X126: a file I/O failure gets the plain folder words, not
        // the raw error.
        assert_eq!(
            confirm_error_message(&CoreError::Io("wallet.sqlite: no space left".into())),
            messages::FILE_PROBLEM
        );
        // P6-R13 F1: a send without a connection says so, and any other
        // failed broadcast is a failed send, never a file problem.
        let io = |start: &str| CoreError::Io(format!("{start}: could not open 3 endpoints"));
        assert_eq!(
            confirm_error_message(&io(rl_core::broadcast::NETWORK_NOT_REACHED)),
            messages::NOT_SENT_OFFLINE
        );
        assert!(
            confirm_error_message(&io(rl_core::broadcast::BROADCAST_FAILED))
                .starts_with("Send failed: ")
        );
    }

    /// P6-V05 (Fable 033a): every review-sheet number for a 1,234,567.5 RTM
    /// draft reads in the grouped form (the sheet adds " RTM").
    #[test]
    fn review_rows_group_thousands() {
        let mut vm = review_vm();
        vm.set_draft(fake_draft(REGTEST_ADDR, 123_456_750_000_000, None, vec![]));
        let rows = vm.outputs();
        assert_eq!(rows[0].amount, "1,234,567.5");
        assert_eq!(rows[0].unit, "RTM");
        assert_eq!(vm.miner_fee_text(), "0.0002");
        // 1,234,567.5 + the 0.0002 fee.
        assert_eq!(vm.total_text(), "1,234,567.5002");
        assert_eq!(vm.recipient_gets_text(), "1,234,567.5");
    }

    /// The fiat helper line groups the sats and names the unit.
    #[test]
    fn fiat_helper_line_groups_the_sats() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.apply_price(Some(FiatPrice {
            price: 0.25,
            currency: "usd".into(),
        }));
        let _ = vm.set_mode(AmountMode::Fiat);
        vm.set_amount("1000");
        assert_eq!(vm.fiat_rtm_text(), "400,000,000,000 sats · 4,000 RTM");
    }

    /// P6-V05 (Fable 033 test 3, scoped to this file): `format_rtm` (no
    /// grouping) feeds only the amount box — every other number on the
    /// Send form and the review sheet uses the grouped display form.
    #[test]
    fn format_rtm_only_feeds_the_amount_box() {
        let src = include_str!("send.rs");
        let body = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(src);
        let uses: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("//") && l.contains("format_rtm"))
            .collect();
        assert_eq!(
            uses,
            [
                // P6-X47: the typed fiat number as the RTM box text.
                ".map(format_rtm)",
                "self.sweep_amount_sats().map(format_rtm).unwrap_or_default()",
                "pub fn format_rtm(sats: u64) -> String {",
            ],
            "format_rtm may only build the amount box's text"
        );
    }

    /// A preview goes STALE when its inputs move (the box back to "…") —
    /// the fee depends on the coins, the rate and the destination.
    #[test]
    fn sweep_preview_goes_stale_when_inputs_change() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert_eq!(vm.sweep_fee_sats(), Some(3_840));

        vm.set_preset(FeePreset::Priority);
        assert_eq!(vm.sweep_fee_sats(), None, "rate changed → stale");

        vm.set_custom_rate("5");
        assert_eq!(vm.sweep_fee_sats(), None, "still stale");

        vm.set_spendable(400_000_000);
        assert_eq!(vm.sweep_amount_sats(), None, "balance changed → stale");
    }
    // ── P6-M4c (FINDINGS M4): Fee included ──

    /// Off for a new form; on, the request carries `SendAmount::FeeIncluded`
    /// with the typed amount (the total) and the hint line shows.
    #[test]
    fn fee_included_sends_the_typed_total() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(REGTEST_ADDR);
        vm.set_spendable(500_000_000);
        vm.set_amount("5");
        assert!(!vm.is_fee_included(), "off for every new send");
        assert_eq!(vm.fee_included_hint(), "");
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::Sats(500_000_000)
        );
        vm.set_fee_included(true);
        assert_eq!(vm.amount_error(), "", "the whole balance is a valid total");
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::FeeIncluded(500_000_000)
        );
        assert!(
            vm.fee_included_hint()
                .starts_with("The fee comes out of this amount")
        );
        // Over the balance is still over the balance.
        vm.set_amount("5.1");
        assert!(vm.amount_error().starts_with("Not enough funds"));
        // Confirmed: off for the next send.
        vm.set_amount("1");
        vm.send_confirmed();
        assert!(!vm.is_fee_included());
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::Sats(100_000_000)
        );
    }

    /// P6-V05 (Fable 003, reverses P6-M4c's exclusion): Send all on ⇒ the
    /// shown Fee included switch is on and locked; a Fee included toggle
    /// event while Send all is on changes nothing; Send all off ⇒ the
    /// switch shows the user's own choice again; the request is `Max`
    /// while Send all is on.
    #[test]
    fn fee_included_is_locked_on_while_send_all_is_on() {
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(REGTEST_ADDR);
        vm.set_spendable(500_000_000);
        vm.set_amount("2");

        // The user's own choice: off.
        vm.set_max(true);
        assert!(vm.fee_included_shown(), "shows on with Send all");
        assert!(!vm.is_fee_included(), "the user's own choice is kept");
        assert!(vm.fee_included_hint().starts_with("The fee comes out"));
        assert_eq!(vm.build_request().expect("request").amount, SendAmount::Max);
        for on in [false, true, false] {
            vm.set_fee_included(on);
            assert!(vm.is_max(), "a Fee included event never turns Send all off");
            assert!(vm.fee_included_shown());
            assert!(!vm.is_fee_included(), "ignored while locked");
            assert_eq!(vm.amount(), "2", "the typed amount is untouched");
            assert_eq!(vm.build_request().expect("request").amount, SendAmount::Max);
        }
        vm.set_max(false);
        assert!(!vm.fee_included_shown(), "back to the user's own (off)");
        assert_eq!(vm.fee_included_hint(), "");
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::Sats(200_000_000)
        );

        // The user's own choice: on — kept across Send all.
        vm.set_fee_included(true);
        vm.set_max(true);
        assert!(vm.fee_included_shown());
        assert_eq!(vm.build_request().expect("request").amount, SendAmount::Max);
        vm.set_max(false);
        assert!(vm.fee_included_shown(), "back to the user's own (on)");
        assert_eq!(
            vm.build_request().expect("request").amount,
            SendAmount::FeeIncluded(200_000_000)
        );
    }

    /// Core's fee-included warning line (P6-M4b's exact shape).
    fn fee_included_warning() -> String {
        "fee included: total 200000000 sat = recipient 199980000 sat + fee 20000 sat (the fee comes out of the recipient's output)".to_owned()
    }

    /// The sheet's Fee included rows: "Recipient gets" is the payment output,
    /// the total is the typed amount, and Core's raw sat line is replaced by
    /// those rows; another warning stays. A plain draft is unchanged.
    #[test]
    fn review_shows_the_fee_included_lines() {
        let mut form = SendVm::new(Chain::Regtest);
        form.set_address(REGTEST_ADDR);
        form.set_spendable(500_000_000);
        form.set_amount("2");
        form.set_fee_included(true);
        let req = form.build_request().expect("request");
        assert_eq!(req.amount, SendAmount::FeeIncluded(200_000_000));
        let mut vm = ReviewVm::new(req, Chain::Regtest);
        vm.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000 - 20_000,
            None,
            vec![fee_included_warning(), "dust output".to_owned()],
        ));
        assert!(vm.fee_included());
        assert_eq!(vm.recipient_gets_text(), "1.9998");
        assert_eq!(vm.miner_fee_text(), "0.0002");
        assert_eq!(vm.total_text(), "2", "the total is the typed amount");
        assert_eq!(vm.warnings(), &["dust output".to_string()]);

        // A plain send keeps every warning and no fee-included rows.
        let mut plain = review_vm();
        plain.set_draft(fake_draft(
            REGTEST_ADDR,
            200_000_000,
            None,
            vec![fee_included_warning()],
        ));
        assert!(!plain.fee_included());
        assert_eq!(plain.warnings(), &[fee_included_warning()]);
    }

    /// P6-V05 (Fable 005, the owner's rule — replaces P6-M4a's after-fee
    /// hand-back): type `1`, Send all on, land a preview, Send all off ⇒
    /// the amount is the typed `1` again, `sync` pushes it into the box,
    /// and the request is `Sats(100_000_000)`.
    #[test]
    fn set_max_off_returns_the_typed_amount() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);
        vm.set_amount("1");
        vm.set_max(true);
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert_eq!(vm.shown_amount(), "4.9999616", "the box shows the sweep");

        vm.set_max(false);
        assert_eq!(vm.amount(), "1", "the typed amount, not the sweep");
        assert_eq!(vm.shown_amount(), "1");
        assert!(vm.push_amount, "sync pushes it into the box once");
        assert_eq!(vm.amount_error(), "");
        let req = vm.build_request().expect("request");
        assert_eq!(req.amount, SendAmount::Sats(100_000_000));
    }

    /// The over-balance error offers "Send all instead" only when a
    /// fresh sweep would still pay above dust (Core's sub-dust line);
    /// no error → no offer; Send all already on → no offer.
    #[test]
    fn offer_send_all_requires_over_balance_and_above_dust() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);

        // Within the balance: no error, no offer.
        vm.set_amount("4");
        assert_eq!(vm.amount_error(), "");
        assert!(!vm.offer_send_all());

        // Over the balance with room above dust: the offer is on.
        vm.set_amount("5.00000384");
        assert!(!vm.amount_error().is_empty());
        assert!(vm.offer_send_all());

        // Send all already on: moot.
        vm.set_max(true);
        assert!(!vm.offer_send_all());
        vm.set_max(false);

        // Dust cases: sweep output <= DUST_P2PKH (546 sat) → no offer.
        let mut small = SendVm::new(Chain::Regtest);
        small.set_address(r);
        small.set_spendable(550); // sweep pays 550 − 10 = 540 < 546
        small.begin_sweep_preview();
        small.apply_sweep_preview(10, 540);
        small.set_amount("6");
        assert!(
            !small.offer_send_all(),
            "sub-dust sweep — Core would refuse"
        );

        let mut edge = SendVm::new(Chain::Regtest);
        edge.set_address(r);
        edge.set_spendable(560); // sweep pays 560 − 10 = 550 > 546
        edge.begin_sweep_preview();
        edge.apply_sweep_preview(10, 550);
        edge.set_amount("6");
        assert!(edge.offer_send_all(), "above the dust line");
    }

    /// `wants_sweep_preview`: the fire conditions (the double-fire
    /// guard + completeness gates).
    #[test]
    fn wants_sweep_preview_gates() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        assert!(!vm.wants_sweep_preview(), "no address, no balance");

        vm.set_spendable(500_000_000);
        assert!(!vm.wants_sweep_preview(), "still no address");

        vm.set_address(r);
        assert!(!vm.wants_sweep_preview(), "nothing asks for it yet");

        vm.set_max(true);
        assert!(vm.wants_sweep_preview());
        vm.begin_sweep_preview();
        assert!(!vm.wants_sweep_preview(), "in flight → no double fire");
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert!(!vm.wants_sweep_preview(), "fresh preview → done");

        // The over-balance error asks for it too — when no fresh
        // preview already covers the (changed) inputs.
        vm.set_max(false);
        vm.set_spendable(400_000_000); // the old preview is now stale
        vm.set_amount("4.00000384");
        assert!(
            vm.wants_sweep_preview(),
            "over balance + stale → refire for the offer"
        );
    }

    /// A failed preview resets the pending state; a stale landing (the
    /// old draft's result arriving after its inputs moved) is dropped —
    /// the numbers were computed for the old inputs.
    #[test]
    fn sweep_preview_failure_and_stale_landing() {
        let r = valid_addr(Chain::Regtest);
        let mut vm = SendVm::new(Chain::Regtest);
        vm.set_address(r);
        vm.set_spendable(500_000_000);

        vm.begin_sweep_preview();
        vm.sweep_preview_failed();
        assert_eq!(vm.sweep_fee_sats(), None);

        vm.begin_sweep_preview();
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert_eq!(vm.sweep_fee_sats(), Some(3_840));
        // The OLD draft's result lands after the balance moved — its
        // fire stamp is spent, so the landing is stale: drop it.
        vm.set_spendable(600_000_000);
        vm.apply_sweep_preview(3_840, 499_996_160);
        assert_eq!(vm.sweep_fee_sats(), None, "stale landing dropped");
        // A fresh fire for the current inputs lands fine.
        vm.begin_sweep_preview();
        vm.apply_sweep_preview(4_000, 595_996_000);
        assert_eq!(vm.sweep_fee_sats(), Some(4_000));
    }
}
