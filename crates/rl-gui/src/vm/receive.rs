//! The Receive screen view model (P5-B2-1, PLAN §7.2 decisions 1–2): the
//! current unused address and its QR symbol, Copy (cookbook pattern 25) and
//! "New address".
//!
//! Pure state — no Slint platform: the screen binds the `Receive` global
//! (`ui/screens/receive.slint`) and [`sync_to_global`] writes it. The address
//! display form uses the wallet chain's Params ([`super::tx_detail::params_for`]
//! — the same helper the tx detail screen uses). The QR payload is the address
//! string itself; an amount request (P5-B2-1b) switches it to a `raptoreum:`
//! URI built by `src/vm/send::uri` (the label joins when it stands — see
//! [`ReceiveVm::qr_payload`]).
//!
//! Data flow (PLAN §4.5): `Core::receive_address` runs on the command thread
//! through [`crate::core_handle::CoreHandle`]; the QR symbol is encoded in the
//! SAME pass (P5-B0-5: off the UI thread) as a `SharedPixelBuffer`, which is
//! the only image data that may cross threads — Slint 1.18.1's `Image` is
//! !Send (its cache is thread-local), so [`ReceiveVm::apply_receive`] builds
//! the `Image`
//! on the UI thread in [`sync_to_global`].
//!
//! Copy never happens on its own (PLAN §7 closed lane): the button's `clicked`
//! fires `copy-requested`, and the view-model side writes through
//! [`crate::clipboard::Clipboard`] — [`ReceiveVm::copy`] is what tests drive
//! with a fake clipboard.

use rl_core::api::CoreError;
use rl_core::{Address, Chain};
use slint::{ComponentHandle, Rgba8Pixel, SharedPixelBuffer};

use crate::clipboard::{Clipboard, ClipboardError};
use crate::{App, Receive as ReceiveGlobal};

use super::router::Screen;
use super::send::parse_rtm_to_sats;
use super::tx_detail::params_for;

/// One `receive_address` result plus its QR symbol (P5-B0-5: encoded off the
/// UI thread, in the same command pass).
#[derive(Clone, Debug)]
pub struct ReceiveData {
    /// The fresh unused address (`Core::receive_address`).
    pub address: Address,
    /// The QR symbol encoding the address's display string (quiet zone
    /// included — src/qr.rs).
    pub qr: SharedPixelBuffer<Rgba8Pixel>,
    /// The address's own label — its row in the address book's OWN half
    /// (`Core::own_labels`, P6-BOOK-2: own labels left the book list and
    /// belong on this screen), looked up in the same command pass;
    /// `None` = the address is unlabelled.
    pub label: Option<String>,
}

/// The receive screen view model: the current unused address, its QR symbol
/// and the in-flight flag for a `receive_address` call.
pub struct ReceiveVm {
    /// The wallet's chain (set from gui.toml by `main`): the address display
    /// form (base58Check prefix / bech32 HRP).
    network: Chain,
    /// The current unused address (None until the first `receive_address`
    /// lands; an error keeps the previous one).
    address: Option<Address>,
    /// The QR symbol of the current payload (None until the first one
    /// encodes; a QR failure keeps the previous symbol).
    qr: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// The payload the current QR symbol encodes ("" = none) — a re-encode
    /// only happens when it changes (P5-B2-1b).
    qr_payload: String,
    /// True while a `receive_address` call is in flight (the "New address"
    /// button stays disabled — cookbook pattern 24).
    in_flight: bool,
    /// The amount field text (raw, as typed; "" = no request).
    amount: String,
    /// The label field text (raw, as typed; "" = none).
    label: String,
    /// The saved label of the current address ("" = none): its own-label row
    /// in the address book (`Core::own_labels`, P6-BOOK-2 — own labels left
    /// the book list and belong on this screen); lands with each
    /// `receive_address` result.
    address_label: String,
    /// The amount validation line ("" = the text is empty or a valid
    /// non-zero RTM decimal — the field's error line, the send form's rules).
    amount_error: String,
    /// The "New address" brake line (P5-FX-018, Michael's D7): shown when a
    /// fresh allocation is refused because 20 unused addresses stand — the
    /// screen explains itself instead of toasting ("" = none).
    new_address_error: String,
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
            address_label: String::new(),
            amount_error: String::new(),
            new_address_error: String::new(),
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
    }

    /// The wallet's chain (a `Copy` out for the command-thread closure).
    #[must_use]
    pub fn network(&self) -> Chain {
        self.network
    }

    /// A `receive_address` call starts (screen entry or a "New address"
    /// press) — the "New address" button stays disabled until it lands. A
    /// fresh request supersedes any stale brake line from an earlier
    /// refusal.
    pub fn begin_fetch(&mut self) {
        self.in_flight = true;
        self.new_address_error.clear();
    }

    /// Apply one `receive_address` outcome — exactly what the command thread
    /// delivers (Ok: the address + its symbol; Err: the previous state stays,
    /// the app VM toasts — EXCEPT the 20-unused brake, P5-FX-018: the screen
    /// explains itself in its error line and no toast fires). The symbol
    /// follows the CURRENT payload (P5-B2-1b): the command-thread buffer when
    /// an amount/label does not stand (it is the bare-address encode,
    /// P5-B0-5), a fresh encode otherwise.
    ///
    /// Returns `true` when a `TooManyUnused` refusal was surfaced in the
    /// screen's error line (the caller must NOT toast it).
    pub fn apply_receive(&mut self, res: Result<ReceiveData, CoreError>) -> bool {
        self.in_flight = false;
        match res {
            Ok(data) => {
                // A landing address clears any stale brake line.
                self.new_address_error.clear();
                // The address first, then the symbol: a failed re-encode keeps
                // the previous symbol (the P5-B2-1 rule).
                let bare = data.address.display(params_for(self.network));
                self.address = Some(data.address);
                // The saved label of the address (P6-BOOK-2): the book's own
                // half looked up in the same command pass; a next result
                // without one clears the line.
                self.address_label = data.label.unwrap_or_default();
                self.rebuild_qr(Some((data.qr, bare)));
                false
            }
            Err(CoreError::TooManyUnused { .. }) => {
                // Michael's D7 (P5-FX-018): the 20-unused brake is explained
                // by the screen's error line, not a toast.
                self.new_address_error =
                    "You already have 20 unused addresses: share one of those, or wait for a payment."
                        .to_owned();
                true
            }
            Err(_) => false, // the app VM toasts (previous state stays)
        }
    }

    /// The address in its display form ("" when none — the screen renders
    /// its placeholder line instead).
    #[must_use]
    pub fn address_text(&self) -> String {
        self.address
            .as_ref()
            .map(|a| a.display(params_for(self.network)))
            .unwrap_or_default()
    }

    /// The address for the screen's main line (P6-UI2a): the display-form
    /// string grouped in fours, so a long address reads at a glance. DISPLAY
    /// ONLY — Copy and the QR keep the raw [`ReceiveVm::address_text`] (a
    /// selection of the grouped line would carry the spaces). `""` when there
    /// is no address (the screen renders its placeholder line instead).
    #[must_use]
    pub fn address_display_text(&self) -> String {
        let bare = self.address_text();
        if bare.is_empty() {
            return String::new();
        }
        group_in_fours(&bare)
    }

    /// The line under the address (P5-B2-F1 F2): "Requesting address…" while
    /// a call is in flight; "Requests 2.5 RTM" (+ " for `<label>`") while a
    /// VALID amount request stands — it says what the QR holds (the copy
    /// stays on the address itself); "" otherwise (the no-address
    /// placeholder is the screen's own business).
    #[must_use]
    pub fn hint(&self) -> String {
        if self.in_flight {
            return "Requesting address…".to_owned();
        }
        let amt = self.amount.trim();
        if amt.is_empty() || !Self::amount_ok(amt) {
            return String::new();
        }
        let mut note = format!("Requests {amt} RTM");
        let lab = self.label.trim();
        if !lab.is_empty() {
            note.push_str(" for ");
            note.push_str(lab);
        }
        note
    }

    /// Whether a `receive_address` call is in flight (the "New address"
    /// button stays disabled — pattern 24).
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// The amount field text (raw, as typed — the field mirrors it back).
    #[must_use]
    pub fn amount_text(&self) -> &str {
        &self.amount
    }

    /// The label field text (raw, as typed — the field mirrors it back).
    #[must_use]
    pub fn label_text(&self) -> &str {
        &self.label
    }

    /// The saved label of the current address ("" = unlabelled): the screen
    /// shows it under the address (P6-BOOK-2 — own labels left the book
    /// list and belong here).
    #[must_use]
    pub fn address_label(&self) -> &str {
        &self.address_label
    }

    /// The line the screen renders under the address (the formatting lives
    /// here, not in the .slint — PLAN §7 rule 1): "" = unlabelled (the
    /// screen collapses the row), otherwise ``Label: <name>``.
    #[must_use]
    pub fn address_label_line(&self) -> String {
        if self.address_label.is_empty() {
            String::new()
        } else {
            format!("Label: {}", self.address_label)
        }
    }

    /// The amount validation line ("" = the text is empty or a valid
    /// non-zero RTM decimal — the field's error line).
    #[must_use]
    pub fn amount_error(&self) -> &str {
        &self.amount_error
    }

    /// The "New address" brake line ("" = none; the screen collapses the
    /// row — P5-FX-018, Michael's D7).
    #[must_use]
    pub fn new_address_error(&self) -> &str {
        &self.new_address_error
    }

    /// An amount field change (P5-B2-1b decision 2): the raw text is stored
    /// and re-validated against the send form's RTM rules; the QR follows —
    /// a valid amount switches the payload to the `raptoreum:` URI, an empty
    /// or invalid one keeps the bare address (the QR never encodes a
    /// malformed URI; the error line explains why).
    pub fn set_amount(&mut self, text: &str) {
        self.amount = text.to_owned();
        let t = text.trim();
        self.amount_error = match parse_rtm_to_sats(t) {
            Ok(0) => "The amount must be more than zero".to_owned(),
            Ok(_) => String::new(),
            Err(e) => e,
        };
        self.rebuild_qr(None);
    }

    /// A label field change (P5-FX-009: the field reports on every edit —
    /// typing or paste): the raw text is stored and folded into the URI the
    /// same way the amount is.
    pub fn set_label(&mut self, text: &str) {
        self.label = text.to_owned();
        self.rebuild_qr(None);
    }

    /// The QR payload for the current state (decision 2): the bare address
    /// string, or — while a VALID amount stands — the `raptoreum:` URI built
    /// by `send::uri::build` with the optional label ("" = no address).
    #[must_use]
    pub fn qr_payload(&self) -> String {
        let addr = self.address_text();
        let amt = self.amount.trim();
        if addr.is_empty() || amt.is_empty() {
            return addr;
        }
        // An invalid amount never reaches the QR (the error line says why) —
        // the symbol stays on the bare address.
        if !Self::amount_ok(amt) {
            return addr;
        }
        let lab = self.label.trim();
        super::send::uri::build(&addr, Some(amt), (!lab.is_empty()).then_some(lab)).unwrap_or(addr)
    }

    /// The form's RTM amount rule (the CLI's `parse_asset_amount`, via
    /// `send::parse_rtm_to_sats`) plus > 0 (a zero request is meaningless —
    /// the same rule `send::uri::parse` enforces on an incoming URI).
    fn amount_ok(amt: &str) -> bool {
        matches!(parse_rtm_to_sats(amt), Ok(s) if s > 0)
    }

    /// Re-encode the QR symbol when its payload changed (P5-B2-1b): the
    /// command-thread buffer is reused when it already encodes the new
    /// payload (`apply_receive` hands it over with its payload — the P5-B0-5
    /// off-thread encode); otherwise the symbol is encoded HERE (a small,
    /// cheap encode — the URI only changes while the user types). A failed
    /// encode keeps the previous symbol (the P5-B2-1 rule).
    fn rebuild_qr(&mut self, fresh: Option<(SharedPixelBuffer<Rgba8Pixel>, String)>) {
        let payload = self.qr_payload();
        if payload.is_empty() {
            self.qr = None;
            self.qr_payload.clear();
            return;
        }
        if payload == self.qr_payload {
            return; // the symbol already encodes this payload
        }
        let buf = match fresh {
            Some((b, encodes)) if encodes == payload => b,
            _ => match crate::qr::qr_to_pixels(&payload) {
                Ok(b) => b,
                Err(_) => return, // a failed encode keeps the previous symbol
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

    /// Copy the current address through `clipboard` (pattern 25: production
    /// is `ArboardClipboard`; tests inject a fake). Errors when there is no
    /// address to copy — nothing is ever written without an explicit user
    /// action (PLAN §7 closed lane).
    pub fn copy(&self, clipboard: &mut dyn Clipboard) -> Result<(), ClipboardError> {
        let text = self.address_text();
        if text.is_empty() {
            return Err(ClipboardError::new("no address to copy"));
        }
        clipboard.copy_text(&text)
    }
}

/// The receive screen's address line, grouped in fours (P6-UI2a): a space
/// after every fourth character. Pure reformat — the raw string is untouched
/// (Copy / QR read it separately); a trailing partial group is kept as-is.
fn group_in_fours(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 4);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// Write the `Receive` global from the view model (P5-B2-1 + P5-B2-1b):
/// the address line, the QR symbol (the Slint `Image` is built HERE on the
/// UI thread — 1.18.1's `Image` is !Send, so only the buffer crosses the
/// command thread; the buffer is Arc-backed, so the clone is cheap), the
/// amount-request fields (the texts two-way bind to the screen's fields;
/// the validation line is the VM's), the hint, the "New address" brake line
/// (P5-FX-018) and the busy flag.
pub fn sync_to_global(app: &App, vm: &ReceiveVm) {
    let g = app.global::<ReceiveGlobal>();
    g.set_address_text(vm.address_text().into());
    // P6-UI2a: the main line shows the grouped form (display only — Copy and
    // the QR keep the raw address above).
    g.set_address_display(vm.address_display_text().into());
    g.set_qr(match vm.qr.as_ref() {
        Some(buf) => slint::Image::from_rgba8(buf.clone()),
        None => slint::Image::default(),
    });
    g.set_amount_value(vm.amount_text().into());
    g.set_amount_error(vm.amount_error().into());
    g.set_label_value(vm.label_text().into());
    g.set_address_label(vm.address_label_line().into());
    g.set_hint(vm.hint().into());
    g.set_new_address_error(vm.new_address_error().into());
    g.set_busy(vm.in_flight);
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
    /// the P2PKH entry for odd tags, the P2SH entry for even ones (the
    /// new-address test needs two distinct addresses). Displayed with the
    /// VM's default chain (`Chain::Mainnet`) — the tests must use the same
    /// params or the base58 version byte differs (the old bech32 fixtures
    /// were chain-blind, which hid this).
    fn sample_address(tag: u8) -> Address {
        let s = if tag.is_multiple_of(2) {
            "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx" // p2sh
        } else {
            "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh" // p2pkh
        };
        Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
    }

    #[test]
    fn the_dormant_bech32_arm_round_trips_through_display_and_parse() {
        // ADR-0004: Core's chainparams define no bech32 HRP — the wallet
        // emits base58 only, and every fixture above is a node-captured
        // base58 vector. The bech32 arm stays for API completeness: ONE
        // round-trip pins its codec (the only Bech32 construction left in
        // the crate).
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
    fn copy_writes_the_display_string_to_the_clipboard() {
        let mut vm = ReceiveVm::new();
        let addr = sample_address(1);
        vm.apply_receive(Ok(ReceiveData {
            address: addr.clone(),
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Mainnet)))
                .expect("qr encodes"),
            label: None,
        }));
        let expected = addr.display(params_for(Chain::Mainnet));
        assert!(!vm.address_text().is_empty(), "an address landed");

        let mut fake = FakeClipboard::default();
        vm.copy(&mut fake).expect("copy succeeds");
        assert_eq!(
            fake.copied,
            vec![expected.as_str()],
            "exactly the RAW display string — the screen's grouped line (P6-UI2a) is display only"
        );
    }

    /// The main line's grouped form (P6-UI2a): a space after every fourth
    /// character, for the base58 display forms the wallet emits (both the
    /// p2pkh and the p2sh vectors are 34 chars — two-char tails, so the
    /// trailing partial group is pinned either way). The raw string is
    /// untouched (Copy reads it — see above).
    #[test]
    fn the_main_line_groups_the_address_in_fours() {
        let mut vm = ReceiveVm::new();
        vm.apply_receive(Ok(ReceiveData {
            address: sample_address(1), // p2pkh, 34 chars
            qr: crate::qr::qr_to_pixels("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh").expect("qr encodes"),
            label: None,
        }));
        assert_eq!(
            vm.address_display_text(),
            "RM8D tKBN KwKw deEP j1EJ ygtd Wrbc Qg5U Fh",
            "34 chars: eight groups of four + a two-char tail"
        );

        vm.apply_receive(Ok(ReceiveData {
            address: sample_address(0), // p2sh, 34 chars
            qr: crate::qr::qr_to_pixels("7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx").expect("qr encodes"),
            label: None,
        }));
        assert_eq!(
            vm.address_display_text(),
            "7eFg ZY4h 5zwP ea6a eYaH eAv1 pfG7 8HCL hx",
            "the other vector groups the same way"
        );
        // Empty until an address lands; the placeholder is the screen's job.
        assert_eq!(ReceiveVm::new().address_display_text(), "");
    }

    #[test]
    fn copy_without_an_address_errors_and_writes_nothing() {
        let vm = ReceiveVm::new();
        let mut fake = FakeClipboard::default();
        assert!(vm.copy(&mut fake).is_err(), "no address → typed error");
        assert!(fake.copied.is_empty(), "nothing reached the clipboard");
    }

    #[test]
    fn the_own_label_lands_with_the_address_and_clears_on_the_next() {
        // P6-BOOK-2: the address's own label (the book's OWN half —
        // Core::own_labels) lands with the result and shows under the
        // address; a next result without one clears the line.
        let mut vm = ReceiveVm::new();
        assert_eq!(vm.address_label(), "");
        assert_eq!(vm.address_label_line(), "", "no address yet: no line");

        let addr = sample_address(1);
        vm.apply_receive(Ok(ReceiveData {
            address: addr.clone(),
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Mainnet)))
                .expect("qr encodes"),
            label: Some("Rent".into()),
        }));
        assert_eq!(vm.address_label(), "Rent");
        assert_eq!(vm.address_label_line(), "Label: Rent");

        // The next address is unlabelled: the line clears.
        let second = sample_address(3);
        let second_text = second.display(params_for(Chain::Mainnet));
        vm.apply_receive(Ok(ReceiveData {
            address: second,
            qr: crate::qr::qr_to_pixels(&second_text).expect("qr encodes"),
            label: None,
        }));
        assert_eq!(vm.address_label(), "");
        assert_eq!(vm.address_label_line(), "");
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

        // "New address" hits the 20-unused brake (P5-FX-018, Michael's D7):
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
}
