//! P6-X132 (the owner, 11-30): the right-click row menu — one global
//! (`RowMenu`, `ui/components/row-menu.slint`) shared by every screen that
//! renders transaction rows (Home, Activity). The menu carries the row's
//! txid (which doubles as the open flag — `""` = closed), the open point,
//! and the item states to the VM. This module holds the VM's state for it
//! plus the two pure rules the items need:
//!
//! - **Copy address** picks the one copyable address of the row — sent: the
//!   one output that is not ours; received: the one of ours that was paid —
//!   and greys the item with the owner's sentence when there is more than
//!   one such address ([`address_for_copy`]);
//! - **Copy amount** hands over the row's amount as plain digits — the row
//!   text without sign, unit or thousands separators, all the decimals it
//!   shows ([`plain_amount`]).
//!
//! The address comes from the SAME `Core::tx_detail` read the transaction
//! page uses, started only when the menu opens — nothing is read before a
//! menu is opened, and an answer that lands after the menu closed or for
//! another row is dropped (the pump arm checks the open txid).

use rl_core::api::TxDetail;
use rl_core::{Address, Params};

use crate::vm::messages;

/// Which row-menu clipboard write just finished (the toast words,
/// P6-X132): Copy address or Copy amount. The transaction-ID copy reuses
/// the transaction page's own toast (`VmResult::TxidCopy`), so it is not a
/// variant here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyWhich {
    /// "Address copied".
    Address,
    /// "Amount copied".
    Amount,
}

/// The menu's state in the VM. `txid = None` = closed (the global's
/// `txid` property is `""` then).
#[derive(Clone, Debug, Default)]
pub struct RowMenuState {
    /// The row's txid (None = the menu is closed).
    pub txid: Option<rl_core::Txid>,
    /// The open point, window coordinates (the box clamps itself inside).
    pub pos_x: f32,
    pub pos_y: f32,
    /// Copy address is enabled (exactly one copyable address, answered).
    pub address_enabled: bool,
    /// The address to copy (display string; `""` while greyed).
    pub address_value: String,
    /// Why Copy address is greyed (`""` = a move to ourselves / no address
    /// known yet — greyed with no reason).
    pub address_reason: String,
    /// Copy amount: the row's amount as plain digits (see [`plain_amount`]).
    pub amount_plain: String,
    /// Edit label shows (base RTM rows only).
    pub edit_label_visible: bool,
    /// View in explorer shows (the "Explorer links" setting on and the
    /// network has an explorer).
    pub explorer_visible: bool,
    /// The keyboard's cursor: the slot index (0..5). Slint's `move` owns it
    /// while the menu is open; the VM resets it to 0 when it opens one.
    pub focused_item: i32,
}

impl RowMenuState {
    /// Open the menu for a row at `x`/`y` (window coordinates): the copy
    /// states start greyed — the address answer arrives with the detail
    /// fetch (or never, node-less), and the first item is focused when the
    /// keyboard opens it.
    pub fn open(&mut self, txid: rl_core::Txid, x: f32, y: f32) {
        self.txid = Some(txid);
        self.pos_x = x;
        self.pos_y = y;
        self.address_enabled = false;
        self.address_value.clear();
        self.address_reason.clear();
        self.focused_item = 0;
    }

    /// Close it (Esc, a press outside, a scroll, a lock, or a choice): no
    /// item can run once the wallet locks or the menu goes.
    pub fn close(&mut self) {
        self.txid = None;
        self.focused_item = 0;
    }

    /// Whether slot `i` shows (items 0..3 always; 4/5 are conditional).
    #[must_use]
    pub fn slot_visible(&self, i: i32) -> bool {
        if i < 4 {
            true
        } else if i == 4 {
            self.edit_label_visible
        } else {
            self.explorer_visible
        }
    }

    /// The keyboard's Up/Down: step the cursor to the next VISIBLE slot by
    /// `delta` (hidden slots skipped, clamped at the ends, no wraparound).
    /// A closed menu moves nothing.
    pub fn move_focused(&mut self, delta: i32) {
        if self.txid.is_none() || delta == 0 {
            return;
        }
        let mut i = self.focused_item;
        let mut tries = 0;
        while tries < 7 {
            i += delta;
            if !(0..=5).contains(&i) {
                return; // clamped at an end
            }
            if self.slot_visible(i) {
                self.focused_item = i;
                return;
            }
            tries += 1;
        }
    }

    /// The detail fetch answered for this row: the address rule applies.
    /// `None` (unknown txid) stays greyed with no reason.
    pub fn apply_detail(&mut self, detail: Option<&TxDetail>, params: &Params) {
        let Some(d) = detail else {
            return;
        };
        let (enabled, value, reason) = address_for_copy(d, params);
        self.address_enabled = enabled;
        self.address_value = value;
        self.address_reason = reason;
    }
}

/// What Copy address answers with: `enabled` (greyed otherwise), the
/// address to copy (`""` when greyed) and the muted reason line
/// ([`messages::CANNOT_COPY_MULTIPLE_OUTPUTS`] /
/// [`messages::CANNOT_COPY_MULTIPLE_ADDRESSES`]; `""` = a move to ourselves
/// or no decodable address — greyed, no reason).
///
/// The strict rule (the owner's words): a SENT row copies the one output
/// that is not ours — a second such output greys it with the outputs
/// sentence; a RECEIVED row copies the one of our outputs that was paid —
/// a second of ours greys it with the addresses sentence. A NET-ZERO row
/// (a move to ourselves) greys with no reason, as a row with no decodable
/// address. Addresses are deduplicated (two outputs to the SAME payee are
/// still one address), so the multiple counts are distinct addresses, not
/// output slots.
#[must_use]
pub fn address_for_copy(detail: &TxDetail, params: &Params) -> (bool, String, String) {
    let mut ours: Vec<Address> = Vec::new();
    let mut payees: Vec<Address> = Vec::new();
    for v in &detail.outputs {
        let Some(a) = &v.address else {
            continue; // undecodable script: not an address to copy
        };
        let list = if v.is_ours { &mut ours } else { &mut payees };
        if !list.iter().any(|x| x.display(params) == a.display(params)) {
            list.push(a.clone());
        }
    }
    if detail.summary.net_sats < 0 {
        // Sent: the payee(s) decide.
        match payees.len() {
            1 => (true, payees[0].display(params), String::new()),
            0 => (false, String::new(), String::new()), // none decodable yet
            _ => (
                false,
                String::new(),
                messages::CANNOT_COPY_MULTIPLE_OUTPUTS.to_owned(),
            ),
        }
    } else if detail.summary.net_sats > 0 {
        // Received: our paying output(s) decide.
        match ours.len() {
            1 => (true, ours[0].display(params), String::new()),
            0 => (false, String::new(), String::new()),
            _ => (
                false,
                String::new(),
                messages::CANNOT_COPY_MULTIPLE_ADDRESSES.to_owned(),
            ),
        }
    } else {
        // Net zero: a move to ourselves (or an oddity with no counterparty)
        // has no address to copy — greyed, no reason.
        (false, String::new(), String::new())
    }
}

/// Copy amount: the row's formatted trailing ("`-1,234.50000000 RTM`") as
/// PLAIN digits — the leading sign and the sub-display marker drop, the
/// thousands separators drop, the trailing unit word drops, and EVERY
/// decimal the row shows stays (`"1234.50000000"`; the app's other exact
/// copies — the review sheets, the send toasts, the CSV — keep their full
/// decimals too, so a browsed row copies what it shows, digit for digit).
#[must_use]
pub fn plain_amount(trailing: &str) -> String {
    let t = trailing.trim();
    let t = t.strip_prefix('+').unwrap_or(t);
    let t = t.strip_prefix('-').unwrap_or(t);
    let t = t.strip_prefix("< ").unwrap_or(t); // the "< 0.01" marker
    let digits = match t.rfind(' ') {
        Some(i) if t[i + 1..].chars().all(|c| c.is_ascii_alphabetic()) => &t[..i],
        _ => t, // no unit word
    };
    digits.replace(',', "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Params;
    use rl_core::api::{ScriptView, TxStatus, TxSummary};

    /// The node-captured mainnet vector addresses (test-vectors/addresses/
    /// mainnet.json — the same three the tx-detail tests parse).
    fn addr(which: u8) -> Address {
        let s = match which {
            0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh (a payee)
            1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh (another)
            _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ", // a receiving output
        };
        Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
    }

    fn detail(net_sats: i64, outputs: &[Address]) -> TxDetail {
        TxDetail {
            summary: TxSummary {
                txid: rl_core::Txid::of(&[7]),
                height: Some(1),
                timestamp: 1,
                status: TxStatus::Final,
                net_sats,
                label: None,
                instant_locked: false,
                consolidation: false,
                reward: None,
                issue: None,
            },
            inputs: Vec::new(),
            outputs: outputs
                .iter()
                .map(|a| ScriptView {
                    script: Vec::new(),
                    address: Some(a.clone()),
                    value_sats: None,
                    is_ours: false,
                    asset: None,
                })
                .collect(),
            miner_fee_sats: None,
            special_fee_sats: None,
        }
    }

    fn detail_ours(net_sats: i64, ours: &[Address], payees: &[Address]) -> TxDetail {
        let mut d = detail(net_sats, payees);
        for a in ours {
            d.outputs.push(ScriptView {
                script: Vec::new(),
                address: Some(a.clone()),
                value_sats: None,
                is_ours: true,
                asset: None,
            });
        }
        d
    }

    #[test]
    fn sent_to_one_address_copies_it() {
        let d = detail_ours(-1_000, &[addr(1)], &[addr(9)]);
        let (on, v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(on, "one payee enables it");
        assert_eq!(v, addr(9).display(&rl_core::Params::MAINNET));
        assert_eq!(r, "");
    }

    #[test]
    fn sent_to_two_addresses_greys_with_the_outputs_sentence() {
        // Two DISTINCT payee addresses (the vector set has three; addr(0) and
        // addr(1) are two of them).
        let d = detail_ours(-1_000, &[], &[addr(0), addr(1)]);
        let (on, v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(!on);
        assert_eq!(v, "");
        assert_eq!(r, messages::CANNOT_COPY_MULTIPLE_OUTPUTS);
    }

    #[test]
    fn received_on_one_of_ours_copies_it() {
        let d = detail_ours(5_000, &[addr(2)], &[]);
        let (on, v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(on);
        assert_eq!(v, addr(2).display(&rl_core::Params::MAINNET));
        assert_eq!(r, "");
    }

    #[test]
    fn received_on_two_of_ours_greys_with_the_addresses_sentence() {
        let d = detail_ours(5_000, &[addr(0), addr(1)], &[]);
        let (on, _v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(!on);
        assert_eq!(r, messages::CANNOT_COPY_MULTIPLE_ADDRESSES);
    }

    #[test]
    fn a_move_to_ourselves_greys_without_a_reason() {
        let d = detail_ours(0, &[addr(2)], &[]);
        let (on, v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(!on, "no counterparty on a self-move");
        assert_eq!(v, "");
        assert_eq!(r, "", "no reason for a self-move");
    }

    #[test]
    fn two_outputs_to_the_same_payee_are_one_address() {
        let d = detail_ours(-2_000, &[], &[addr(9), addr(9)]);
        let (on, v, r) = address_for_copy(&d, &rl_core::Params::MAINNET);
        assert!(on, "same payee twice is still one address");
        assert_eq!(v, addr(9).display(&rl_core::Params::MAINNET));
        assert_eq!(r, "");
    }

    #[test]
    fn plain_amount_strips_sign_separators_and_unit() {
        assert_eq!(
            plain_amount("-1,234.50000000 RTM"),
            "1234.50000000",
            "the card's example: all its decimals stay"
        );
        assert_eq!(plain_amount("+1.50 RTM"), "1.50");
        assert_eq!(plain_amount("0.00 RTM"), "0.00");
        assert_eq!(
            plain_amount("-< 0.01 RTM"),
            "0.01",
            "the marker drops, the digits stay"
        );
        assert_eq!(plain_amount("12.5 BTC"), "12.5", "an asset unit drops too");
    }

    #[test]
    fn the_menu_state_open_close_lifecycle() {
        let mut s = RowMenuState::default();
        assert!(s.txid.is_none(), "closed by default");
        s.open(rl_core::Txid::of(&[5]), 12.0, 34.0);
        assert!(s.txid.is_some());
        assert_eq!((s.pos_x, s.pos_y), (12.0, 34.0));
        assert_eq!(
            s.focused_item, 0,
            "the first item when the keyboard opens it"
        );
        assert!(!s.address_enabled, "greyed until the answer");
        s.close();
        assert!(s.txid.is_none(), "closed");
    }
}
