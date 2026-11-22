//! Transaction detail screen (P5-B1-3, PLAN §7.2): amounts, fee breakdown,
//! status word ("Unconfirmed n/6" → "Confirmed", P6-BADGE-2), inputs/outputs,
//! label and an opt-in explorer link.
//!
//! P6-M9 (FINDINGS M9/M12): every row with an address carries the full
//! address for its copy icon; a foreign input shows the address its P2PKH
//! scriptSig names (rl-core derives it) without an amount; an incoming
//! payment's fee line reads "Paid by the sender".
//!
//! The VM holds the selected txid plus the `Core::tx_detail` result (and the
//! latest tip for the status word) and renders it into the `TxDetail` global
//! via [`sync_to_global`]. Formatting is unit-tested here; no logic lives in
//! `ui/screens/tx-detail.slint` (PLAN §7 rule 1).

use crate::clipboard::{Clipboard, ClipboardError};
use crate::vm::{format, router::Screen};
use crate::{App, BadgeStatus, ScriptRow, TxDetail as TxDetailGlobal};
use rl_core::api::{ScriptView, TxSummary};
use rl_core::{Address, Chain, Params, Txid};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// The documented Raptoreum explorer base (the public mainnet endpoint —
/// `rl_core::asset_meta` rung 3; there is no public regtest explorer).
pub const MAINNET_EXPLORER_BASE: &str = "https://explorer.raptoreum.com";

/// One script side of the detail (an input or output), formatted for display.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptRowView {
    /// The display address, or what the script is when it has none
    /// ([`script_label`]: "Unknown script", "Data (OP_RETURN)", "Empty
    /// script" — P5-B1-F2 finding 4).
    pub address: String,
    /// P6-M9: the FULL display address the row's copy icon copies — ""
    /// when the script has no address (the icon hides).
    pub copy_address: String,
    /// The formatted value; "" for an address with no known value (a
    /// foreign input: a light wallet has no previous output, P6-M9); "—"
    /// when the side has neither.
    pub value: String,
    /// Whether this wallet is the (known) holder of the script.
    pub ours: bool,
    /// The asset reference (short id, with the unique index when unique) or
    /// "" for RTM.
    pub asset: String,
}

/// The formatted view of the screen. Empty strings / empty lists hide their
/// elements in the slint screen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DetailView {
    /// A detail exists for the selected txid (`false` = "not found").
    pub found: bool,
    /// A `Core::tx_detail` fetch is in flight.
    pub loading: bool,
    /// The displayed txid (hex, natural order) — "" when none selected.
    pub txid: String,
    /// The txid middle-truncated for display (the txid row): first 8 + "…"
    /// + last 8 of the full hex above. Copy hands over the FULL hex.
    pub txid_short: String,
    /// The status badge colour variant ([`format::status_badge`]).
    pub badge: BadgeStatus,
    /// The full status word ("Unconfirmed 0/6", "Unconfirmed 1/6", "Confirmed")
    /// — the same mapping as Activity/Home (P6-BADGE-2 item 3); the count is
    /// folded in, so there is no separate "n of 6" line.
    pub badge_label: String,
    /// A verified InstantSend lock: the badge shows the lock icon.
    pub instant_locked: bool,
    /// The net amount ("+0.5 RTM" / "-0.4 RTM").
    pub amount: String,
    /// The absolute time of the tx ("Jan 12, 2026, 14:30", UTC) or "—".
    pub time: String,
    /// The miner-fee line ([`miner_fee_line`]: the fee, "Paid by the
    /// sender", "Unknown", or "" for a zero fee).
    pub miner_fee: String,
    /// The special-fee line (futures/assets, "" = none).
    pub special_fee: String,
    /// The user label ("" = none; read-only here, P5-B2-2 adds editing).
    pub label: String,
    /// The input rows.
    pub inputs: Vec<ScriptRowView>,
    /// The output rows.
    pub outputs: Vec<ScriptRowView>,
    /// The explorer URL ("" = hidden — the setting is off or the network has
    /// no public explorer).
    pub explorer_url: String,
}

/// The tx's label edit (P5-B2-2 decision 1): the address being labelled —
/// the tx's label address (P5-FX-018: a sent tx's payee output, a received
/// tx's receiving output — [`TxDetailVm::address`]) — and the name currently
/// in
/// the edit field. `None` = not editing (the label renders read-only, as
/// P5-B1-3 shipped). The save goes through `Core::set_label` (P5-C1-1); the
/// the app VM issues it and applies the result (`AppVm::apply_tx_label`,
/// src/vm/mod.rs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelDraft {
    /// The address the edit labels (the payee, or our receiving output).
    pub address: Address,
    /// The name currently typed ("" clears the label on save).
    pub name: String,
}

/// The screen VM (P5-B1-3): the selected txid, the `Core::tx_detail` result,
/// the latest tip and the gui.toml settings the screen reads.
pub struct TxDetailVm {
    /// The route this screen occupies.
    _screen: Screen,
    /// The selected txid (None = the screen is not open on anything).
    txid: Option<Txid>,
    /// The detail result (None = unknown txid → "not found").
    detail: Option<rl_core::api::TxDetail>,
    /// A fetch is in flight (between [`Self::open`] and [`Self::apply`]).
    loading: bool,
    /// The latest tip height — the reference for the status word.
    tip_height: Option<u32>,
    /// gui.toml `explorer_links` (default off → the link is hidden).
    explorer_links: bool,
    /// The wallet's chain — address display params and the explorer base.
    network: Chain,
    /// The label edit (P5-B2-2 decision 1) — `None` = the label renders
    /// read-only (P5-B1-3's shape).
    label_draft: Option<LabelDraft>,
}

impl Default for TxDetailVm {
    fn default() -> Self {
        Self {
            _screen: Screen::TxDetail,
            txid: None,
            detail: None,
            loading: false,
            tip_height: None,
            explorer_links: false,
            // Matches the gui.toml default (a gui.toml-less node is mainnet).
            network: Chain::Mainnet,
            label_draft: None,
        }
    }
}

/// The fee breakdown (P5-B1-3): the miner-fee line and the special-fee line
/// (futures/assets, whole RTM → satoshi). Zero or unknown fees render ""
/// (the screen hides them).
#[must_use]
pub fn fee_breakdown(miner: Option<u64>, special: Option<u64>) -> (String, String) {
    let miner = miner
        .filter(|&f| f > 0)
        .map(format::amount_string)
        .unwrap_or_default();
    let special = special
        .filter(|&f| f > 0)
        .map(format::amount_string)
        .unwrap_or_default();
    (miner, special)
}

/// The miner-fee line (P6-M9, FINDINGS M12). An incoming payment (net +)
/// was paid for by its sender — the fee is the sender's, and its inputs'
/// values are unknown to a light wallet — so it reads "Paid by the
/// sender". An own send shows its real fee; one whose fee cannot be
/// computed (a foreign input among ours) reads "Unknown", never a bare
/// label. A zero fee stays "" (as [`fee_breakdown`]).
#[must_use]
pub fn miner_fee_line(net_sats: i64, miner: Option<u64>) -> String {
    if net_sats > 0 {
        return "Paid by the sender".to_owned();
    }
    match miner {
        Some(fee) => fee_breakdown(Some(fee), None).0,
        None => "Unknown".to_owned(),
    }
}

/// The txid row's display form (P6-UI2b): middle-truncated — the first 8
/// and last 8 characters, the dropped middle behind "…" ("8f091a2d…14e4ba6e").
/// A hex id has no word boundaries of interest and is ASCII, so byte slices
/// are safe; an id of 16 chars or fewer passes through whole (truncating it
/// would hide more than it keeps).
#[must_use]
pub fn short_id(hex: &str) -> String {
    if hex.len() > 16 {
        format!("{}…{}", &hex[..8], &hex[hex.len() - 8..])
    } else {
        hex.to_owned()
    }
}

/// One script side of the detail, formatted (an address-less script renders
/// what it is via [`script_label`]). P6-M9: an address with no known value
/// — a foreign input, whose address rl-core reads from its P2PKH scriptSig
/// — shows no amount (""); a side with neither keeps "—". The full address
/// rides along for the row's copy icon.
#[must_use]
pub fn script_row(view: &ScriptView, network: Chain) -> ScriptRowView {
    let address = view
        .address
        .as_ref()
        .map(|a| a.display(params_for(network)));
    let value = match (view.value_sats, &address) {
        (Some(v), _) => format::amount_string(v),
        (None, Some(_)) => String::new(),
        (None, None) => "—".to_owned(),
    };
    ScriptRowView {
        address: address
            .clone()
            .unwrap_or_else(|| script_label(&view.script).to_owned()),
        copy_address: address.unwrap_or_default(),
        value,
        ours: view.is_ours,
        asset: view
            .asset
            .as_ref()
            .map(|t| {
                if t.is_unique {
                    format!("{} #{}", t.asset_id, t.unique_id.unwrap_or(0))
                } else {
                    t.asset_id.clone()
                }
            })
            .unwrap_or_default(),
    }
}

/// The label for a script that has no decoded address (P5-B1-F2 finding 4):
/// an OP_RETURN output (`script[0] == 0x6a` — Core's `OP_RETURN = 0x6a`,
/// src/script/script.h:84) is data; P6-M9: an empty script is empty (only a
/// script the wallet cannot read is "Unknown script"). A bare "—" reads as
/// a missing value, so the row shows what it is.
#[must_use]
pub fn script_label(script: &[u8]) -> &'static str {
    match script.first() {
        None => "Empty script",
        Some(&0x6a) => "Data (OP_RETURN)",
        Some(_) => "Unknown script",
    }
}

/// The params for the wallet's chain (address display forms).
#[must_use]
pub fn params_for(network: Chain) -> &'static Params {
    match network {
        Chain::Mainnet => &Params::MAINNET,
        Chain::Regtest => &Params::REGTEST,
    }
}

/// The explorer URL (P5-B1-3 decision 2): only the mainnet has a public
/// explorer, so regtest returns "" (the link is hidden).
#[must_use]
pub fn explorer_url(network: Chain, txid: &Txid) -> String {
    match network {
        Chain::Mainnet => format!("{MAINNET_EXPLORER_BASE}/tx/{txid}"),
        Chain::Regtest => String::new(),
    }
}

/// Open `url` in the system browser (xdg-open on Linux, `open` on macOS,
/// `start` on Windows). Non-blocking: the browser is spawned, not waited on.
pub fn open_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .spawn()?;
    #[cfg(target_os = "macos")]
    std::process::Command::new("open").arg(url).spawn()?;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    std::process::Command::new("xdg-open").arg(url).spawn()?;
    Ok(())
}

impl TxDetailVm {
    /// An empty screen (nothing selected, loading state clear).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The route this screen occupies.
    #[must_use]
    pub const fn screen() -> Screen {
        Screen::TxDetail
    }

    /// The wallet's chain (set from gui.toml by `main`): address display and
    /// the explorer base.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
    }

    /// gui.toml `explorer_links` (default off → the link is hidden).
    pub fn set_explorer_links(&mut self, on: bool) {
        self.explorer_links = on;
    }

    /// Select a tx to show: the load goes in flight until [`Self::apply`]
    /// lands.
    pub fn open(&mut self, txid: Txid) {
        self.txid = Some(txid);
        self.detail = None;
        self.loading = true;
    }

    /// The selected txid (the label write's activity-row target; `None` =
    /// nothing selected).
    #[must_use]
    pub fn txid(&self) -> Option<Txid> {
        self.txid
    }

    /// Copy the selected tx to the clipboard (P6-UI2b, pattern 25): the row
    /// shows the middle-truncated form, Copy hands over the FULL display hex.
    /// A typed error when nothing is selected (the row is hidden then anyway).
    /// The production caller runs this on the command thread (AppVm — the
    /// clipboard object is created there, headless → a typed error, never a
    /// panic); tests drive it straight with a fake clipboard.
    pub fn copy(&self, clipboard: &mut dyn Clipboard) -> Result<(), ClipboardError> {
        let Some(txid) = self.txid else {
            return Err(ClipboardError::new("no transaction selected"));
        };
        clipboard.copy_text(&txid.to_display_hex())
    }

    /// The `Core::tx_detail` result: `Some(d)` = found, `None` = the ledger
    /// does not know the txid → "not found". A fresh load also closes the
    /// label edit (its draft belonged to the previous selection).
    pub fn apply(&mut self, detail: Option<rl_core::api::TxDetail>) {
        self.loading = false;
        self.detail = detail;
        self.label_draft = None;
    }

    /// A tip update (the status-word reference).
    pub fn set_tip(&mut self, height: u32) {
        self.tip_height = Some(height);
    }

    /// A `TxChanged` flush row: refresh this screen's summary when the txid
    /// matches (the badge follows the new `TxStatus`).
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        if self.txid != Some(tx.txid) {
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            d.summary = tx.clone();
        }
    }

    /// The formatted view (builds the model rows and the status word).
    #[must_use]
    pub fn view(&self) -> DetailView {
        let txid = self.txid.map(|t| t.to_display_hex()).unwrap_or_default();
        // P6-UI2b: the row's middle-truncated form of the same hex (Copy
        // hands over the full string above).
        let txid_short = short_id(&txid);
        let Some(d) = self.detail.as_ref() else {
            return DetailView {
                found: false,
                loading: self.loading,
                txid,
                txid_short,
                ..Default::default()
            };
        };
        let s = &d.summary;
        let (_, special_fee) = fee_breakdown(d.miner_fee_sats, d.special_fee_sats);
        // P6-M9: an incoming payment's fee is the sender's ("Paid by the
        // sender"); an own send keeps its real fee ("Unknown" if a foreign
        // input hides it).
        let miner_fee = miner_fee_line(s.net_sats, d.miner_fee_sats);
        // Fable 031 (B5): no special-fee row on a RECEIVED tx — the fee is
        // charged to the sender's tx, so ours shows nothing ("" hides the
        // row). A sent tx keeps it.
        let special_fee = if s.net_sats > 0 {
            String::new()
        } else {
            special_fee
        };
        // P6-BADGE-2 item 3: the status line uses the same words as Activity
        // and Home ("Unconfirmed 1/6" / "Confirmed") — the count is folded
        // into the badge, so there is no separate "n of 6" line.
        let sb = format::status_badge(s.status, s.height, self.tip_height, s.instant_locked);
        DetailView {
            found: true,
            loading: self.loading,
            txid,
            txid_short,
            badge: sb.badge,
            badge_label: sb.label,
            instant_locked: sb.instant_locked,
            amount: format::net_amount(s.net_sats),
            time: format::absolute_time(s.timestamp),
            miner_fee,
            special_fee,
            label: s.label.clone().unwrap_or_default(),
            inputs: d
                .inputs
                .iter()
                .map(|v| script_row(v, self.network))
                .collect(),
            outputs: d
                .outputs
                .iter()
                .map(|v| script_row(v, self.network))
                .collect(),
            explorer_url: if self.explorer_links {
                explorer_url(self.network, &s.txid)
            } else {
                String::new()
            },
        }
    }

    /// The address the label edit writes (P5-FX-018, Michael's D6 — the
    /// write must land where Core READS labels from, i.e. the outputs): a
    /// SENT tx (net −) labels the PAYEE — the first output that isn't ours;
    /// a RECEIVED tx (net +) labels OUR receiving output's address. A
    /// self-transfer (no foreign output) falls back to our own output; a
    /// net-zero oddity with no ours output falls back to the first output.
    /// `None` when no detail is loaded or no involved output decodes to an
    /// address (the screen hides the edit then — there is no address to
    /// label).
    #[must_use]
    pub fn address(&self) -> Option<Address> {
        let d = self.detail.as_ref()?;
        // The first DECODABLE address on each side (Core's `first_labeled_output`
        // scans every output, so an undecodable script is skipped, not fatal).
        let payee = d
            .outputs
            .iter()
            .filter(|v| !v.is_ours)
            .find_map(|v| v.address.clone());
        let ours = d
            .outputs
            .iter()
            .filter(|v| v.is_ours)
            .find_map(|v| v.address.clone());
        if d.summary.net_sats < 0 {
            // Sent: the payee first (a self-transfer has none — our output).
            payee.or(ours)
        } else {
            // Received (or net zero): our receiving output first.
            ours.or(payee)
        }
    }

    /// Begin the label edit: the field prefills the current label ("" =
    /// none) and targets [`Self::address`]. A no-op without a labelable
    /// address (the screen hides the edit button then).
    pub fn begin_label_edit(&mut self) {
        let Some(address) = self.address() else {
            return;
        };
        let name = self
            .detail
            .as_ref()
            .and_then(|d| d.summary.label.clone())
            .unwrap_or_default();
        self.label_draft = Some(LabelDraft { address, name });
    }

    /// A label edit is open (the screen swaps the read-only line for the
    /// edit field + Save/Cancel then).
    #[must_use]
    pub fn label_editing(&self) -> bool {
        self.label_draft.is_some()
    }

    /// The edit field's text (a copy out for [`sync_to_global`]).
    #[must_use]
    pub fn label_edit_value(&self) -> String {
        self.label_draft
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_default()
    }

    /// The edit field changed (live mirror — a save reads the draft back
    /// through [`Self::label_draft`]).
    pub fn set_label_text(&mut self, t: impl Into<String>) {
        if let Some(d) = self.label_draft.as_mut() {
            d.name = t.into();
        }
    }

    /// Cancel the edit (no write; the read-only line returns).
    pub fn cancel_label_edit(&mut self) {
        self.label_draft = None;
    }

    /// The pending edit (a clone out — the app VM issues the
    /// `Core::set_label` write with it; `None` = not editing).
    #[must_use]
    pub fn label_draft(&self) -> Option<LabelDraft> {
        self.label_draft.clone()
    }

    /// A `Core::set_label` result for the pending edit landed (P5-FX-018):
    /// `Ok` CLOSES the edit and nothing more — the new label is NOT patched
    /// in place. Core resolves a tx's label from its outputs, so the UI
    /// settles the write by RE-READING (the app VM refetches this detail
    /// and refreshes the affected history rows); showing the draft's text
    /// before that read would display a label Core would not return.
    /// `Err` keeps the edit open for a retry (the app VM toasts).
    pub fn finish_label_edit(&mut self, ok: bool) {
        if ok {
            self.label_draft = None; // the edit is done ("" cleared the label)
        }
        // Err: the edit stays open for a retry.
    }
}

/// Render the VM into the `TxDetail` global (called on the Slint thread).
pub fn sync_to_global(app: &App, vm: &TxDetailVm) {
    let v = vm.view();
    let g = app.global::<TxDetailGlobal>();
    g.set_loading(v.loading);
    g.set_found(v.found);
    g.set_txid(SharedString::from(v.txid));
    g.set_txid_short(SharedString::from(v.txid_short));
    g.set_badge_status(v.badge);
    g.set_badge_label(SharedString::from(v.badge_label));
    g.set_instant_locked(v.instant_locked);
    g.set_amount(SharedString::from(v.amount));
    g.set_time(SharedString::from(v.time));
    g.set_miner_fee(SharedString::from(v.miner_fee));
    g.set_special_fee(SharedString::from(v.special_fee));
    g.set_label(SharedString::from(v.label));
    // The label edit (P5-B2-2 decision 1, P5-FX-018): editable = the tx has
    // a labelable output (the payee, or our receiving output); editing = the
    // field is up; the field mirrors the draft.
    g.set_label_editable(vm.address().is_some());
    g.set_label_editing(vm.label_editing());
    g.set_label_edit_value(SharedString::from(vm.label_edit_value()));
    g.set_inputs(ModelRc::new(VecModel::from(
        v.inputs
            .into_iter()
            .map(|r| ScriptRow {
                address: SharedString::from(r.address),
                copy_address: SharedString::from(r.copy_address),
                value: SharedString::from(r.value),
                ours: r.ours,
                asset: SharedString::from(r.asset),
            })
            .collect::<Vec<_>>(),
    )));
    g.set_outputs(ModelRc::new(VecModel::from(
        v.outputs
            .into_iter()
            .map(|r| ScriptRow {
                address: SharedString::from(r.address),
                copy_address: SharedString::from(r.copy_address),
                value: SharedString::from(r.value),
                ours: r.ours,
                asset: SharedString::from(r.asset),
            })
            .collect::<Vec<_>>(),
    )));
    g.set_explorer_url(SharedString::from(v.explorer_url));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Address;
    use rl_core::AssetTransfer;
    use rl_core::api::TxStatus;

    /// A stored-order txid with a single non-zero byte.
    fn txid(n: u8) -> Txid {
        let mut b = [0u8; 32];
        b[31] = n;
        Txid::from_stored(b)
    }

    /// A mainnet P2PKH test address (key hash `[1; 20]` — base58check
    /// verified against the Core `CMainParams` prefix 60).
    const MAINNET_TEST_ADDR: &str = "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ";

    /// A FOREIGN (payee) mainnet P2PKH test address — the node-captured
    /// vector (test-vectors/addresses/mainnet.json), for label-target tests.
    const PAYEE_TEST_ADDR: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";

    fn script(address: bool, ours: bool, value: Option<u64>) -> ScriptView {
        let addr = if address {
            Some(Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address"))
        } else {
            None
        };
        ScriptView {
            script: vec![0x76, 0x41],
            address: addr,
            value_sats: value,
            is_ours: ours,
            asset: None,
        }
    }

    /// A decodable output on an EXPLICIT address (the payee in a sent tx —
    /// `script()` only knows our own address).
    fn script_at(addr: &str, ours: bool, value: Option<u64>) -> ScriptView {
        ScriptView {
            script: vec![0x76, 0x41],
            address: Some(Address::parse(addr, &Params::MAINNET).expect("test address")),
            value_sats: value,
            is_ours: ours,
            asset: None,
        }
    }

    #[test]
    fn status_word_folds_the_confirmation_count() {
        // P6-BADGE-2 item 3: the status line reads "Unconfirmed n/6" until six
        // blocks, then "Confirmed" — the count is folded into the word (no
        // separate "n of 6" line).
        // Mined at 100 under tip 102 → three confirmations → "Unconfirmed 3/6".
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), Some(102), false).label,
            "Unconfirmed 3/6"
        );
        // Six blocks (100 under 105) → "Confirmed" (no count).
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), Some(105), false).label,
            "Confirmed"
        );
        // A ChainLock (Final) → "Confirmed" from its first block.
        assert_eq!(
            format::status_badge(TxStatus::Final, Some(100), Some(102), false).label,
            "Confirmed"
        );
        // InstantSend-locked once in a block → "Confirmed", with the lock.
        let sb = format::status_badge(TxStatus::Confirmed, Some(100), Some(100), true);
        assert_eq!(sb.label, "Confirmed");
        assert!(sb.instant_locked);
        // No tip: a mined row can't count → "Unconfirmed" (word only).
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), None, false).label,
            "Unconfirmed"
        );
    }

    #[test]
    fn fee_lines() {
        assert_eq!(
            fee_breakdown(Some(10_000), Some(200_000_000)),
            ("0.0001 RTM".to_owned(), "2 RTM".to_owned())
        );
        // Unknown miner fee → "" (hidden); zero special → "".
        assert_eq!(fee_breakdown(None, Some(0)), (String::new(), String::new()));
        assert_eq!(
            fee_breakdown(Some(0), Some(0)),
            (String::new(), String::new())
        );
        assert_eq!(fee_breakdown(None, None), (String::new(), String::new()));
    }

    #[test]
    fn an_incoming_payment_s_fee_is_paid_by_the_sender() {
        // P6-M9 (FINDINGS M12): the Fee card said "Miner fee" with no
        // amount on a receive — the fee is the sender's, unknown here.
        assert_eq!(miner_fee_line(1_000_000_000, None), "Paid by the sender");
        // Whatever the ledger computed, a net-positive tx's fee was paid
        // by its sender.
        assert_eq!(miner_fee_line(1, Some(10_000)), "Paid by the sender");
        // Through the view: Michael's +10 RTM receive, 11 foreign inputs.
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![foreign_p2pkh_input(); 11],
            ..labelled_detail(None)
        }));
        assert_eq!(vm.view().miner_fee, "Paid by the sender");
    }

    #[test]
    fn an_own_send_keeps_its_real_fee() {
        assert_eq!(miner_fee_line(-50_000_000, Some(10_000)), "0.0001 RTM");
        // A send whose fee cannot be computed (a foreign input among ours)
        // says so — never a bare "Miner fee" label.
        assert_eq!(miner_fee_line(-50_000_000, None), "Unknown");
        // A zero fee stays hidden, as before.
        assert_eq!(miner_fee_line(-1, Some(0)), "");
        // Through the view: our coin in, the payee + change out.
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                net_sats: -1_100,
                ..labelled_detail(None).summary
            },
            inputs: vec![script(true, true, Some(2_000))],
            outputs: vec![
                script_at(PAYEE_TEST_ADDR, false, Some(1_000)),
                script(true, true, Some(900)),
            ],
            miner_fee_sats: Some(100),
            special_fee_sats: None,
        }));
        assert_eq!(vm.view().miner_fee, "0.000001 RTM");
    }

    /// A foreign P2PKH input as rl-core reports it (P6-M9): its scriptSig
    /// (a DER-shaped signature push + a 33-byte key push), the address that
    /// key names, no value (no previous output in a light wallet).
    fn foreign_p2pkh_input() -> ScriptView {
        let mut script_sig = vec![71, 0x30];
        script_sig.extend([0x11; 70]);
        script_sig.push(33);
        script_sig.push(0x02);
        script_sig.extend([0x33; 32]);
        ScriptView {
            script: script_sig,
            address: Some(Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("test address")),
            value_sats: None,
            is_ours: false,
            asset: None,
        }
    }

    #[test]
    fn a_p2pkh_input_shows_its_address_without_an_amount() {
        // P6-M9 (FINDINGS M12): each input read "Unknown script —".
        let r = script_row(&foreign_p2pkh_input(), Chain::Mainnet);
        assert_eq!(r.address, PAYEE_TEST_ADDR, "the address its key names");
        assert_eq!(r.value, "", "no amount: the previous output is unknown");
        assert_eq!(r.copy_address, PAYEE_TEST_ADDR, "the copy icon's text");
        assert!(!r.ours);
        // Through the view, every one of the 11 inputs.
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![foreign_p2pkh_input(); 11],
            ..labelled_detail(None)
        }));
        let v = vm.view();
        assert_eq!(v.inputs.len(), 11);
        assert!(
            v.inputs
                .iter()
                .all(|r| r.address == PAYEE_TEST_ADDR && r.value.is_empty()),
            "no input reads \"Unknown script —\""
        );
    }

    #[test]
    fn a_non_p2pkh_input_is_an_unknown_script() {
        // A foreign input whose scriptSig names no address (a P2SH spend:
        // OP_0 <sig> <redeem script>): only now "Unknown script".
        let v = ScriptView {
            script: vec![0x00, 0x47, 0x30, 0x44],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        };
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.address, "Unknown script");
        assert_eq!(r.value, "—", "neither an address nor a value");
        assert_eq!(r.copy_address, "", "nothing to copy: no icon");
        // An empty script is not "unknown": it is empty.
        let r = script_row(
            &ScriptView {
                script: Vec::new(),
                ..v
            },
            Chain::Mainnet,
        );
        assert_eq!(r.address, "Empty script");
        assert_eq!(r.copy_address, "");
    }

    #[test]
    fn row_forms() {
        // An RTM row: the display address and the formatted value.
        let r = script_row(&script(true, true, Some(50_000_000)), Chain::Mainnet);
        assert!(r.address.starts_with('R'));
        assert_eq!(r.copy_address, MAINNET_TEST_ADDR, "the full address");
        assert_eq!(r.value, "0.5 RTM");
        assert!(r.ours);
        assert_eq!(r.asset, "");
        // Address-less script: labelled by what it is, not a bare "—".
        let r = script_row(&script(false, false, None), Chain::Mainnet);
        assert_eq!(r.address, "Unknown script");
        assert_eq!(r.value, "—");
        assert!(!r.ours);
        // An OP_RETURN output (0x6a prefix) is data.
        let mut v = script(false, false, Some(0));
        v.script = vec![0x6a, 0x04, 0xde, 0xad];
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.address, "Data (OP_RETURN)");
    }

    #[test]
    fn script_labels() {
        // 0x6a is Core's OP_RETURN (src/script/script.h:84).
        assert_eq!(script_label(&[0x6a]), "Data (OP_RETURN)");
        assert_eq!(script_label(&[0x6a, 0x04]), "Data (OP_RETURN)");
        assert_eq!(script_label(&[0x76, 0x41]), "Unknown script");
        assert_eq!(script_label(&[]), "Empty script");
    }

    #[test]
    fn row_asset_reference() {
        let mut v = script(true, false, Some(100));
        v.asset = Some(AssetTransfer {
            asset_id: txid(7).to_display_hex(),
            amount: 1,
            is_unique: true,
            unique_id: Some(5),
        });
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.asset, format!("{} #5", txid(7).to_display_hex()));
        v.asset.as_mut().unwrap().is_unique = false;
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.asset, txid(7).to_display_hex());
    }

    #[test]
    fn explorer_link_mainnet_only() {
        let t = txid(1);
        assert_eq!(
            explorer_url(Chain::Mainnet, &t),
            format!("https://explorer.raptoreum.com/tx/{t}")
        );
        assert_eq!(explorer_url(Chain::Regtest, &t), "");
    }

    #[test]
    fn open_apply_roundtrip_and_tx_change() {
        let mut vm = TxDetailVm::new();
        assert!(!vm.view().loading);
        assert!(!vm.view().found);

        vm.open(txid(1));
        assert!(vm.view().loading);
        assert!(!vm.view().found);

        // Six confirmations (100 under 105) → "Confirmed" (no count).
        vm.set_tip(105);
        let mut d = rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: 50_000_000,
                height: Some(100),
                timestamp: 1_700_000_000,
                label: Some("alice".to_owned()),
                instant_locked: false,
            },
            inputs: vec![script(true, true, Some(100_000_000))],
            outputs: vec![script(true, false, Some(50_000_000))],
            miner_fee_sats: Some(10_000),
            special_fee_sats: None,
        };
        vm.apply(Some(d.clone()));
        let v = vm.view();
        assert!(v.found);
        assert!(!v.loading);
        assert_eq!(v.badge, BadgeStatus::Confirmed);
        assert_eq!(v.badge_label, "Confirmed"); // the word, no count
        assert_eq!(v.amount, "+0.5 RTM");
        // P6-M9: a received tx's fee was the sender's.
        assert_eq!(v.miner_fee, "Paid by the sender");
        assert_eq!(v.special_fee, "");
        assert_eq!(v.label, "alice");
        assert_eq!(v.inputs.len(), 1);
        assert_eq!(v.outputs.len(), 1);
        assert_eq!(v.explorer_url, ""); // the setting defaults off

        // A TxChanged for the same txid refreshes the summary: a freshly
        // unmined payment reads "Unconfirmed 0/6".
        d.summary.status = TxStatus::Unconfirmed;
        d.summary.height = None;
        vm.apply_tx(&d.summary);
        let v = vm.view();
        assert_eq!(v.badge, BadgeStatus::Pending);
        assert_eq!(v.badge_label, "Unconfirmed 0/6");

        // A TxChanged for another txid: untouched.
        let other = rl_core::api::TxSummary {
            txid: txid(2),
            status: TxStatus::Dropped,
            net_sats: 0,
            height: None,
            timestamp: 0,
            label: None,
            instant_locked: false,
        };
        vm.apply_tx(&other);
        assert_eq!(vm.view().badge, BadgeStatus::Pending);
    }

    #[test]
    fn apply_none_is_not_found() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(9));
        vm.apply(None);
        let v = vm.view();
        assert!(!v.loading);
        assert!(!v.found);
        assert_eq!(v.txid, txid(9).to_display_hex());
    }

    #[test]
    fn explorer_setting_gates_the_url() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Final,
                net_sats: 0,
                height: Some(50),
                timestamp: 0,
                label: None,
                instant_locked: false,
            },
            inputs: vec![],
            outputs: vec![],
            miner_fee_sats: None,
            special_fee_sats: None,
        }));
        assert_eq!(vm.view().explorer_url, "");
        vm.set_explorer_links(true);
        assert_eq!(
            vm.view().explorer_url,
            format!("https://explorer.raptoreum.com/tx/{}", txid(1))
        );
        vm.set_network(Chain::Regtest);
        assert_eq!(vm.view().explorer_url, "");
    }

    /// A loaded RECEIVED payment (net +): the foreign payer's coin in, OUR
    /// receiving output at MAINNET_TEST_ADDR out (P5-FX-018: the label edit
    /// targets an OUTPUT — for a received tx, this one).
    fn labelled_detail(label: Option<&str>) -> rl_core::api::TxDetail {
        rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: 1_000,
                height: Some(10),
                timestamp: 0,
                label: label.map(str::to_owned),
                instant_locked: false,
            },
            inputs: vec![script(false, false, Some(2_000))],
            outputs: vec![script(true, true, Some(1_000))],
            miner_fee_sats: None,
            special_fee_sats: None,
        }
    }

    #[test]
    fn label_edit_prefills_and_saves_through_the_draft() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        // Our receiving output carries MAINNET_TEST_ADDR — that is the
        // address the edit writes (P5-FX-018: received txs label the
        // receiving output).
        let expected = Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address");
        assert_eq!(vm.address(), Some(expected.clone()));
        assert!(!vm.label_editing());

        vm.begin_label_edit();
        assert!(vm.label_editing());
        assert_eq!(vm.label_edit_value(), "alice", "the field prefills");
        vm.set_label_text("Alice P.");
        let draft = vm.label_draft().expect("the pending edit");
        assert_eq!(draft.address, expected);
        assert_eq!(draft.name, "Alice P.");

        // The write lands: the edit closes, but the label is NOT patched in
        // place — the screen keeps showing what Core last returned…
        vm.finish_label_edit(true);
        assert!(!vm.label_editing());
        assert_eq!(vm.view().label, "alice", "no optimistic patch");
        assert_eq!(vm.label_edit_value(), "", "the field is down");
        // …until the re-read (the app VM refetches the detail) settles it.
        vm.apply(Some(labelled_detail(Some("Alice P."))));
        assert_eq!(vm.view().label, "Alice P.", "the re-read shows the write");
    }

    #[test]
    fn the_address_to_label_follows_the_direction() {
        let payee =
            Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("the payee vector parses");
        let mut vm = TxDetailVm::new();

        // A SENT tx (net −): the payee's output FIRST, our change after —
        // the label goes on the PAYEE, not the change address (and never
        // on the input the coin was spent from).
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: -1_000,
                height: Some(10),
                timestamp: 0,
                label: None,
                instant_locked: false,
            },
            inputs: vec![script(true, true, Some(2_000))],
            outputs: vec![
                script_at(PAYEE_TEST_ADDR, false, Some(1_000)), // the payee
                script(true, true, Some(900)),                  // change to us
            ],
            miner_fee_sats: None,
            special_fee_sats: None,
        }));
        assert_eq!(
            vm.address(),
            Some(payee.clone()),
            "a sent tx labels its payee"
        );

        // A RECEIVED tx (net +): our receiving output is labelled.
        vm.open(txid(2));
        vm.apply(Some(labelled_detail(None)));
        let ours = Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address");
        assert_eq!(
            vm.address(),
            Some(ours.clone()),
            "a received tx labels its receiving output"
        );

        // A SELF-TRANSFER (net −, every output ours): no foreign output —
        // the label falls back to our own output.
        vm.open(txid(3));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(3),
                status: TxStatus::Confirmed,
                net_sats: -100,
                height: Some(11),
                timestamp: 0,
                label: None,
                instant_locked: false,
            },
            inputs: vec![script(true, true, Some(1_000))],
            outputs: vec![script(true, true, Some(900))],
            miner_fee_sats: None,
            special_fee_sats: None,
        }));
        assert_eq!(
            vm.address(),
            Some(ours),
            "a self-transfer labels our output"
        );
    }

    #[test]
    fn label_edit_without_a_labelable_output_is_a_noop() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        // Received, but our output's script does not decode to an address
        // (and there is no foreign output either) — nothing to label.
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![script(false, false, Some(1_000))],
            outputs: vec![script(false, true, Some(1_000))],
            ..labelled_detail(None)
        }));
        assert_eq!(vm.address(), None, "no decodable output — nothing to label");
        vm.begin_label_edit();
        assert!(!vm.label_editing(), "the edit cannot open");
    }

    #[test]
    fn label_edit_error_keeps_the_draft_open() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(None)));
        vm.begin_label_edit();
        vm.set_label_text("Bob");
        vm.finish_label_edit(false);
        assert!(vm.label_editing(), "the retry keeps the edit open");
        assert_eq!(vm.label_edit_value(), "Bob");
        assert_eq!(vm.view().label, "", "the failed write changed nothing");
    }

    #[test]
    fn label_edit_clears_with_an_empty_name() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        vm.begin_label_edit();
        vm.set_label_text("");
        // A successful clear closes the edit; the old label stands until
        // the re-read (Core's fresh read carries no label).
        vm.finish_label_edit(true);
        assert!(!vm.label_editing());
        assert_eq!(vm.view().label, "alice", "no optimistic patch");
        vm.apply(Some(labelled_detail(None)));
        assert_eq!(vm.view().label, "", "the re-read shows the cleared label");
    }

    #[test]
    fn a_fresh_load_closes_the_label_edit() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(None)));
        vm.begin_label_edit();
        assert!(vm.label_editing());
        vm.open(txid(2));
        vm.apply(Some(labelled_detail(Some("carol"))));
        assert!(
            !vm.label_editing(),
            "the draft belonged to the old selection"
        );
    }

    #[test]
    fn cancel_label_edit_drops_the_draft() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        vm.begin_label_edit();
        vm.set_label_text("nope");
        vm.cancel_label_edit();
        assert!(!vm.label_editing());
        assert_eq!(vm.label_draft(), None);
        assert_eq!(vm.view().label, "alice", "no write: the label stands");
    }

    // ── P6-UI2b: the txid row's truncated form and the full-txid copy ────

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

    /// The P6-UI2b fixture txid, by its DISPLAY hex (the 64-char form the
    /// row truncates and Copy copies; stored bytes are its reverse — AGENTS
    /// rule 7). Head and tail differ, so a wrong truncation cannot hide.
    const FIXTURE_TXID_DISPLAY: &str =
        "8f091a2d00000000000000000000000000000000000000000000000014e4ba6e";

    fn fixture_txid() -> Txid {
        Txid::from_display_hex(FIXTURE_TXID_DISPLAY).expect("fixture hex parses")
    }

    #[test]
    fn short_id_middle_truncates_the_display_hex() {
        // 64 hex chars: first 8 + "…" + last 8 (the middle 48 dropped).
        assert_eq!(short_id(FIXTURE_TXID_DISPLAY), "8f091a2d…14e4ba6e");
        // The boundary: 16 chars stay whole (truncating would keep only 8).
        assert_eq!(short_id("0123456789abcdef"), "0123456789abcdef");
        // 17 chars truncate (head 8 + tail 8 overlap by one char).
        assert_eq!(short_id("0123456789abcdeff"), "01234567…9abcdeff");
        // An empty id stays empty (the row is hidden while none selected).
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn the_view_carries_the_truncated_form_of_the_full_hex() {
        let mut vm = TxDetailVm::new();
        vm.open(fixture_txid());
        // Before the detail lands (loading): the truncated row still has its
        // id (the selection predates the fetch) and the full hex rides along.
        let v = vm.view();
        assert!(v.loading);
        assert_eq!(v.txid, FIXTURE_TXID_DISPLAY, "the full display hex");
        assert_eq!(
            v.txid_short, "8f091a2d…14e4ba6e",
            "the row's middle-truncated form"
        );
        // With the detail (found): both forms stand.
        vm.apply(Some(labelled_detail(None)));
        let v = vm.view();
        assert!(v.found);
        assert_eq!(v.txid, FIXTURE_TXID_DISPLAY);
        assert_eq!(v.txid_short, "8f091a2d…14e4ba6e");
        // Nothing selected: both forms are empty (the row hides).
        assert_eq!(TxDetailVm::new().view().txid, "");
        assert_eq!(TxDetailVm::new().view().txid_short, "");
    }

    #[test]
    fn copy_puts_the_full_txid_on_the_clipboard() {
        // Pattern 25: the row shows the truncated form; Copy hands over the
        // FULL display hex — exactly one string, nothing truncated.
        let mut vm = TxDetailVm::new();
        vm.open(fixture_txid());
        vm.apply(Some(labelled_detail(None)));
        let mut fake = FakeClipboard::default();
        vm.copy(&mut fake).expect("copy succeeds");
        assert_eq!(
            fake.copied,
            vec![FIXTURE_TXID_DISPLAY.to_owned()],
            "exactly the full hex — not the row's truncated form"
        );
    }

    #[test]
    fn copy_without_a_selection_errors_and_writes_nothing() {
        let vm = TxDetailVm::new();
        let mut fake = FakeClipboard::default();
        assert!(vm.copy(&mut fake).is_err(), "no selection → typed error");
        assert!(fake.copied.is_empty(), "nothing reached the clipboard");
    }
}
