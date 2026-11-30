//! P6-X88 (SMARTNODE-CORE-SPEC F5, T1-1): the Tools page's "Smartnode
//! collateral" list (`ui/screens/tools-collateral.slint`).
//!
//! Core locks every coin of exactly the smartnode collateral amount
//! (`Core::collateral_coins`); this list shows each one with an Unlock /
//! Lock button. Unlock asks first (spending the coin ends its smartnode);
//! Lock goes at once. Each change goes to `Core::set_collateral_locked`
//! (persisted per wallet), then the list is read again. The list is read
//! each time Tools opens.
//!
//! The Core calls go through a door (the Tools card's pattern): the
//! production door uses the [`CoreHandle`]; tests hand in a fake.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rl_core::OutPoint;
use rl_core::api::{CollateralCoin, CoreError};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::messages;
use super::{AppVm, VmResult, flatten_result, with_vm};
use crate::core_handle::CoreHandle;
use crate::{App, ToolsCollateral as CollateralGlobal, ToolsCollateralRow};

/// A door call's answer (run on the Core thread).
pub type CollateralDone<T> = Box<dyn FnOnce(Result<T, CoreError>) + Send + 'static>;

/// The Core calls the collateral list makes.
pub trait CollateralDoor: Send + Sync {
    /// `Core::collateral_coins`.
    fn coins(&self, done: CollateralDone<Vec<CollateralCoin>>);
    /// `Core::set_collateral_locked`.
    fn set_locked(&self, outpoint: OutPoint, locked: bool, done: CollateralDone<()>);
}

/// The production door: the app's Core handle.
pub struct CoreCollateralDoor {
    handle: CoreHandle,
}

impl CoreCollateralDoor {
    /// A door over the app's Core handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self { handle }
    }
}

impl CollateralDoor for CoreCollateralDoor {
    fn coins(&self, done: CollateralDone<Vec<CollateralCoin>>) {
        self.handle.call(
            |core, rt| rt.block_on(core.collateral_coins()),
            move |res| done(flatten_result(res)),
        );
    }

    fn set_locked(&self, outpoint: OutPoint, locked: bool, done: CollateralDone<()>) {
        self.handle.call(
            move |core, rt| rt.block_on(core.set_collateral_locked(outpoint, locked)),
            move |res| done(flatten_result(res)),
        );
    }
}

/// A Core answer for the list.
#[derive(Debug)]
pub enum CollateralResult {
    /// The collateral coins and their lock state.
    Coins(Result<Vec<CollateralCoin>, CoreError>),
    /// A lock change landed (or was refused).
    Set(Result<(), CoreError>),
}

/// The list's state.
#[derive(Default)]
pub struct CollateralVm {
    door: Option<Arc<dyn CollateralDoor>>,
    coins: Vec<CollateralCoin>,
    /// The coin whose Unlock is asking for confirmation.
    confirm: Option<OutPoint>,
    error: String,
    /// A lock change is on its way.
    busy: bool,
}

impl CollateralVm {
    /// The list over the app's Core handle (none: the list stays empty).
    #[must_use]
    pub fn new(handle: Option<CoreHandle>) -> Self {
        Self {
            door: handle.map(|h| Arc::new(CoreCollateralDoor::new(h)) as Arc<dyn CollateralDoor>),
            ..Self::default()
        }
    }
}

/// "1,800,000 RTM".
fn amount_text(sats: u64) -> String {
    format!("{} RTM", rl_core::amount::format_grouped(sats))
}

/// The short outpoint: the txid's first 8 and last 4 hex digits, then
/// the output index ("1a2b3c4d…9f8e:1").
fn short_outpoint(op: &OutPoint) -> String {
    let hex = op.txid.to_display_hex();
    let head = hex.get(..8).unwrap_or(&hex);
    let tail = hex.get(hex.len().saturating_sub(4)..).unwrap_or("");
    format!("{head}…{tail}:{}", op.vout)
}

impl AppVm {
    /// Tests: replace the door (the production one uses the Core handle).
    pub fn set_collateral_door(&mut self, door: Arc<dyn CollateralDoor>) {
        self.collateral.door = Some(door);
    }

    /// Push the list into its global.
    pub(super) fn sync_collateral(&self) {
        let g = self.app.global::<CollateralGlobal>();
        let c = &self.collateral;
        let rows: Vec<ToolsCollateralRow> = c
            .coins
            .iter()
            .map(|coin| ToolsCollateralRow {
                amount: amount_text(coin.amount_sats).into(),
                outpoint: short_outpoint(&coin.outpoint).into(),
                state: if coin.locked {
                    crate::i18n::tr("Locked").into_owned().into()
                } else {
                    crate::i18n::tr("Unlocked: a send can spend it")
                        .into_owned()
                        .into()
                },
                locked: coin.locked,
            })
            .collect();
        g.set_rows(ModelRc::new(VecModel::from(rows)));
        let confirm = c
            .confirm
            .and_then(|op| c.coins.iter().position(|coin| coin.outpoint == op))
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(-1);
        g.set_confirm_index(confirm);
        g.set_error(SharedString::from(c.error.as_str()));
        g.set_busy(c.busy);
    }

    /// Entering Tools: no question open, the list read again.
    pub(super) fn enter_collateral(&mut self) {
        self.collateral.confirm = None;
        self.collateral.error.clear();
        self.sync_collateral();
        self.read_collateral();
    }

    fn read_collateral(&mut self) {
        let Some(door) = self.collateral.door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.coins(Box::new(move |res| {
            let _ = tx.send(VmResult::Collateral(CollateralResult::Coins(res)));
        }));
    }

    fn coin_at(&self, index: i32) -> Option<OutPoint> {
        let i = usize::try_from(index).ok()?;
        self.collateral.coins.get(i).map(|c| c.outpoint)
    }

    /// A row's Unlock: ask first.
    fn collateral_unlock_pressed(&mut self, index: i32) {
        if self.collateral.busy {
            return;
        }
        self.collateral.confirm = self.coin_at(index);
        self.collateral.error.clear();
        self.sync_collateral();
    }

    /// "Keep it locked": the question closes, nothing changes.
    fn collateral_unlock_cancelled(&mut self) {
        self.collateral.confirm = None;
        self.sync_collateral();
    }

    /// "Unlock this coin".
    fn collateral_unlock_confirmed(&mut self) {
        if let Some(op) = self.collateral.confirm.take() {
            self.set_collateral(op, false);
        }
    }

    /// A row's Lock: at once (locking never spends anything).
    fn collateral_lock_pressed(&mut self, index: i32) {
        if let Some(op) = self.coin_at(index) {
            self.set_collateral(op, true);
        }
    }

    fn set_collateral(&mut self, op: OutPoint, locked: bool) {
        if self.collateral.busy {
            return;
        }
        let Some(door) = self.collateral.door.clone() else {
            return;
        };
        self.collateral.busy = true;
        self.collateral.error.clear();
        self.sync_collateral();
        let tx = self.results_tx.clone();
        door.set_locked(
            op,
            locked,
            Box::new(move |res| {
                let _ = tx.send(VmResult::Collateral(CollateralResult::Set(res)));
            }),
        );
    }

    pub(super) fn apply_collateral_result(&mut self, r: CollateralResult) {
        match r {
            CollateralResult::Coins(Ok(coins)) => {
                self.collateral.coins = coins;
                let still = self.collateral.confirm.is_some_and(|op| {
                    self.collateral
                        .coins
                        .iter()
                        .any(|c| c.outpoint == op && c.locked)
                });
                if !still {
                    self.collateral.confirm = None;
                }
            }
            CollateralResult::Coins(Err(e)) => {
                // No stale rows (another wallet's, say): the section hides;
                // Core's lock holds whatever the list shows.
                tracing::warn!(error = %e, "smartnode collateral: reading the list failed");
                self.collateral.coins.clear();
                self.collateral.confirm = None;
            }
            CollateralResult::Set(res) => {
                self.collateral.busy = false;
                if let Err(e) = res {
                    self.collateral.error = messages::collateral_change_failed(&e).into_owned();
                }
                // The list again, from Core.
                self.read_collateral();
            }
        }
        self.sync_collateral();
    }
}

/// Wire the list's callbacks.
pub fn wire_collateral(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<CollateralGlobal>();
    let v = vm.clone();
    g.on_unlock_pressed(move |i| with_vm(&v, |vm| vm.collateral_unlock_pressed(i)));
    let v = vm.clone();
    g.on_lock_pressed(move |i| with_vm(&v, |vm| vm.collateral_lock_pressed(i)));
    let v = vm.clone();
    g.on_unlock_confirmed(move || with_vm(&v, AppVm::collateral_unlock_confirmed));
    let v = vm.clone();
    g.on_unlock_cancelled(move || with_vm(&v, AppVm::collateral_unlock_cancelled));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Txid;

    #[test]
    fn the_short_outpoint_keeps_both_ends_and_the_index() {
        let txid = Txid::from_display_hex(
            "1a2b3c4d00000000000000000000000000000000000000000000000000009f8e",
        )
        .unwrap_or_else(|e| panic!("txid: {e:?}"));
        assert_eq!(
            short_outpoint(&OutPoint { txid, vout: 1 }),
            "1a2b3c4d…9f8e:1"
        );
        assert_eq!(amount_text(1_800_000 * 100_000_000), "1,800,000 RTM");
    }
}
