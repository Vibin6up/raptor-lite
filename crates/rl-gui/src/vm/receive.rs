//! The Receive screen view model (P5-B2-1, PLAN §7.2 decisions 1–2): the
//! current unused address and its QR symbol, Copy (cookbook pattern 25) and
//! "New address".
//!
//! Pure state — no Slint platform: the screen binds the `Receive` global
//! (`ui/screens/receive.slint`) and [`sync_to_global`] writes it. The address
//! display form uses the wallet chain's Params ([`super::tx_detail::params_for`]
//! — the same helper the tx detail screen uses); the QR payload is the address
//! string itself (P5-B2-1b switches it to the `raptoreum:` URI from
//! `src/vm/uri.rs`).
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
    /// The QR symbol of the current address string (None until the first one
    /// encodes; a QR failure keeps the previous symbol).
    qr: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// True while a `receive_address` call is in flight (the "New address"
    /// button stays disabled — cookbook pattern 24).
    in_flight: bool,
}

impl Default for ReceiveVm {
    fn default() -> Self {
        Self {
            // Matches the gui.toml default (a gui.toml-less node is mainnet).
            network: Chain::Mainnet,
            address: None,
            qr: None,
            in_flight: false,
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
    /// press) — the "New address" button stays disabled until it lands.
    pub fn begin_fetch(&mut self) {
        self.in_flight = true;
    }

    /// Apply one `receive_address` outcome — exactly what the command thread
    /// delivers (Ok: the address + its symbol; Err: the previous state stays,
    /// the app VM toasts).
    pub fn apply_receive(&mut self, res: Result<ReceiveData, CoreError>) {
        self.in_flight = false;
        if let Ok(data) = res {
            // The symbol first, then the address: a QR failure keeps BOTH
            // previous values (they always belong to one address).
            self.qr = Some(data.qr);
            self.address = Some(data.address);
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

    /// The hint line: "Requesting address…" while a call is in flight, ""
    /// otherwise (the no-address placeholder is the screen's own business).
    #[must_use]
    pub fn hint(&self) -> &'static str {
        if self.in_flight {
            "Requesting address…"
        } else {
            ""
        }
    }

    /// Whether a `receive_address` call is in flight (the "New address"
    /// button stays disabled — pattern 24).
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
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

/// Write the `Receive` global from the view model (P5-B2-1): the address
/// line, the QR symbol (the Slint `Image` is built HERE on the UI thread —
/// 1.18.1's `Image` is !Send, so only the buffer crosses the command thread;
/// the buffer is Arc-backed, so the clone is cheap), the hint and the busy
/// flag.
pub fn sync_to_global(app: &App, vm: &ReceiveVm) {
    let g = app.global::<ReceiveGlobal>();
    g.set_address_text(vm.address_text().into());
    g.set_qr(match vm.qr.as_ref() {
        Some(buf) => slint::Image::from_rgba8(buf.clone()),
        None => slint::Image::default(),
    });
    g.set_hint(vm.hint().into());
    g.set_busy(vm.in_flight);
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A regtest bech32 address with a known display form (a 20-byte program,
    /// BIP-173 v0 — the same shape the wallet would hand back on regtest).
    fn sample_address(tag: u8) -> Address {
        Address::Bech32 {
            hrp: "bcrt".to_string(),
            program: (0..20u8).map(|b| b.wrapping_add(tag)).collect(),
        }
    }

    #[test]
    fn copy_writes_the_display_string_to_the_clipboard() {
        let mut vm = ReceiveVm::new();
        let addr = sample_address(1);
        vm.apply_receive(Ok(ReceiveData {
            address: addr.clone(),
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Regtest)))
                .expect("qr encodes"),
        }));
        let expected = addr.display(params_for(Chain::Regtest));
        assert!(!vm.address_text().is_empty(), "an address landed");

        let mut fake = FakeClipboard::default();
        vm.copy(&mut fake).expect("copy succeeds");
        assert_eq!(
            fake.copied,
            vec![expected.as_str()],
            "exactly the display string"
        );
    }

    #[test]
    fn copy_without_an_address_errors_and_writes_nothing() {
        let vm = ReceiveVm::new();
        let mut fake = FakeClipboard::default();
        assert!(vm.copy(&mut fake).is_err(), "no address → typed error");
        assert!(fake.copied.is_empty(), "nothing reached the clipboard");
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
            qr: crate::qr::qr_to_pixels(&addr.display(params_for(Chain::Regtest)))
                .expect("qr encodes"),
        }));
        assert_eq!(vm.address_text(), addr.display(params_for(Chain::Regtest)));
        assert!(vm.qr_buffer().is_some());
        vm.apply_receive(Err(CoreError::NotStarted));
        assert_eq!(vm.address_text(), addr.display(params_for(Chain::Regtest)));
        assert!(
            vm.qr_buffer().is_some(),
            "the old symbol survives a failed fetch"
        );
    }
}
