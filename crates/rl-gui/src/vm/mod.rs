//! View models (PLAN §7 rule 1): no business logic in the `.slint` files —
//! screens are layout + bindings, and formatting/state live here in Rust with
//! unit tests.
//!
//! The module map is one-to-one with the screens (P5-A1-2 decision 1):
//! `router` owns the back stack, `lock` owns the lock screen state, and every
//! other screen has a stub module its card will fill in. `AppVm` ties the
//! app-wide pieces together — the router stack, the toast queue and the
//! lock/auto-lock state — and `wire` hooks the app's globals to it.
//!
//! Secrets at lock (P5-FX-014 / Fable 014): `AppVm::show_lock` calls
//! `AppVm::clear_secret_globals` — ONE function listing every
//! secret-bearing Slint global it wipes: the onboarding-create words model,
//! the restore words + passphrase fields, the import WIF field (its reveal
//! toggle goes back to masked) and the `SendReview` password. The VM's
//! zeroized mirrors wipe with their fields, so a submit can never ride on
//! words the field no longer shows. What is NOT wiped: Slint's own copies —
//! each `TextInput`'s text and its undo history are unreachable from the
//! app, and setting the bound property to `""` does not clear the undo
//! stack — and the typed onboarding password fields (form input the retry
//! keeps). The WIF field itself is masked by default (`password` input, a
//! "Show WIF" toggle reveals it); words are never copyable by a button,
//! logged or toasted, and `Debug` stays redacted.

pub mod about;
pub mod activity;
pub mod address_book;
pub mod asset_create; // P6-AS9a: the create-asset form (fields, pickers, review request)
pub mod asset_mint; // P6-AS10: owned assets and minting
pub mod assets;
pub mod backup;
pub mod collateral; // P6-X88: Tools → Smartnode collateral (the lock list)
pub mod date_pick; // P6-V45: the kit date picker's date math
pub mod export; // P6-V46: Tools → Export transactions (CSV)
pub mod file_dialog;
pub mod format;
pub mod futures;
pub mod home;
pub mod lock;
mod messages;
pub mod onboarding_create;
pub mod onboarding_import;
pub mod onboarding_restore;
pub mod onboarding_services;
pub mod password_checklist;
pub mod price; // P6-X39: the fiat price lookup (and its test seam)
pub mod receive;
pub mod router;
pub mod row_menu; // P6-X132: the right-click row menu (one global, every row screen)
pub mod scan_steps; // P6-X63b: the first-scan screens' step list + total bar
pub mod second_factor;
pub mod send;
pub mod send_review_future;
pub mod settings;
pub mod settings_network;
pub mod settings_security;
pub mod spend_window;
pub mod sync_bar; // P6-X110
pub mod sync_eta; // P6-X110
pub mod time_settings;
pub mod tools;
pub mod tx_detail;

use std::collections::VecDeque;
use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use rl_core::api::{
    AssetBalance, AssetMintDraft, CoreConfig, CoreError, CoreWarning, Draft, FutureLock,
    HistoryQuery, SecretString, Settings, TxDetail, TxKind, TxKinds, TxSummary, UpdateInfo,
    WALLET_DAT_ONE_WALLET_WARNING, WalletInfo, WordError,
};
use rl_core::{Address, Chain, MetaSource, Txid};
use slint::ComponentHandle;
use slint::SharedString;

use crate::clipboard::{ArboardClipboard, Clipboard, ClipboardError};
use crate::config::GuiConfig;
use crate::core_handle::CoreHandle;
use crate::events::UiFlush;
use crate::vm::address_book::BookWrite;
use crate::vm::router::Screen;
use crate::vm::tx_detail::params_for;
use crate::{
    About as AboutGlobal, Activity as ActivityGlobal, AddressBook as AddressBookGlobal, App,
    Assets as AssetsGlobal, AutoLock, Futures as FuturesGlobal, Home as HomeGlobal,
    Lock as LockGlobal, Nav as NavGlobal, Onboarding as OnboardingGlobal,
    OnboardingImport as OnboardingImportGlobal,
    OnboardingImportChoose as OnboardingImportChooseGlobal,
    OnboardingRestore as OnboardingRestoreGlobal, OnboardingServices as OnboardingServicesGlobal,
    OnboardingWelcome as OnboardingWelcomeGlobal, Receive as ReceiveGlobal, Router as RouterGlobal,
    RowMenu, RowMenuItemId, Security as SecurityGlobal, SendReview, Settings as SettingsGlobal,
    SettingsNetwork as SettingsNetworkGlobal, Toasts, Tools as ToolsGlobal,
    TopStrip as TopStripGlobal, TxDetail as TxDetailGlobal,
};
use zeroize::{Zeroize, Zeroizing};

/// P6-X132: which row-menu clipboard write this is — the toast words differ
/// (the transaction-ID copy reuses the transaction page's own toast).
#[derive(Clone, Copy)]
enum RowMenuCopyTarget {
    /// "Transaction id copied" (`VmResult::TxidCopy`).
    Txid,
    /// "Address copied".
    Address,
    /// "Amount copied".
    Amount,
}

/// The kind of a toast (decision 2: the queue carries info, success, warning
/// and error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToastKind {
    /// Neutral information (LowPeers, Message, confirmations like "Copied").
    Info,
    /// A confirmed action (a send accepted).
    Success,
    /// A degraded-but-working condition (a Rescan).
    Warning,
    /// Something failed (an ElectrumDisagreement).
    Error,
}

impl ToastKind {
    /// The UI discriminant (toast styling hook for later cards).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            ToastKind::Info => 0,
            ToastKind::Success => 1,
            ToastKind::Warning => 2,
            ToastKind::Error => 3,
        }
    }
}

/// One queued toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// The kind (see [`ToastKind`]).
    pub kind: ToastKind,
    /// The user-facing message (user-safe — never a secret, PLAN §8).
    pub message: String,
    /// Sticky toasts stay on screen until the user dismisses them (Escape);
    /// a newer toast waits behind them (P6-X24). Non-sticky ones
    /// auto-dismiss after 4 s.
    pub sticky: bool,
}

/// The toast queue (decision 2): one visible at a time; the rest wait.
///
/// P5-FX-007 (Fable 007): a toast must not keep the queue clogged.
/// Identical consecutive toasts collapse to one (a recurring warning is one
/// toast, not a parade), and the waiting line is capped at
/// `TOAST_QUEUE_CAP` (the oldest ordinary toast drops).
///
/// P6-X24 (delta a5F7, the owner's Q1): a sticky toast is one the user must
/// read (a changed wallet file, an Electrum disagreement, a send's
/// lone-peer caveat), so it stays on screen until dismissed: a newer toast
/// waits behind it instead of replacing it (P5-FX-007's rule dropped it
/// with the next "Few peers" line). A sticky toast raised again collapses
/// wherever its first copy is, and the cap never drops a waiting one while
/// an ordinary toast can go instead (P6-X54: the incoming ordinary toast
/// included).
#[derive(Default)]
pub struct ToastQueue {
    current: Option<Toast>,
    queued: VecDeque<Toast>,
}

impl ToastQueue {
    /// An empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a toast.
    ///
    /// - identical to the on-screen toast or the last queued one → dropped
    ///   (consecutive duplicates collapse); a sticky toast identical to any
    ///   queued one is dropped too;
    /// - otherwise queued behind the on-screen one (a sticky one on screen
    ///   included: it stays until dismissed), and the waiting line is kept
    ///   at `TOAST_QUEUE_CAP` by dropping the oldest ordinary toast. When
    ///   every waiting one is sticky, an incoming ordinary toast is the one
    ///   dropped (P6-X54, a5 GPT F6: a routine line never evicts a toast the
    ///   user must read); an incoming sticky one drops the oldest.
    pub fn push(&mut self, toast: Toast) {
        if self.current.as_ref() == Some(&toast) {
            return; // identical to the on-screen toast: collapse
        }
        if self.queued.back() == Some(&toast) {
            return; // identical to the last queued toast: collapse
        }
        if toast.sticky && self.queued.contains(&toast) {
            return; // a sticky toast raised again: it is already waiting
        }
        if self.queued.len() >= TOAST_QUEUE_CAP {
            // Keep the newest `TOAST_QUEUE_CAP`, sticky ones first.
            match self.queued.iter().position(|t| !t.sticky) {
                Some(i) => {
                    let _ = self.queued.remove(i);
                }
                // Only sticky toasts wait: a routine one never evicts them.
                None if !toast.sticky => return,
                None => {
                    let _ = self.queued.pop_front();
                }
            }
        }
        self.queued.push_back(toast);
    }

    /// The toast currently on screen (one at a time).
    #[must_use]
    pub fn current(&self) -> Option<&Toast> {
        self.current.as_ref()
    }

    /// Promote the next queued toast if nothing is showing.
    ///
    /// Returns what is now on screen (possibly unchanged).
    #[must_use]
    pub fn promote(&mut self) -> Option<Toast> {
        if self.current.is_none() {
            self.current = self.queued.pop_front();
        }
        self.current().cloned()
    }

    /// Dismiss the on-screen toast (auto or manual) and promote the next.
    ///
    /// Returns the dismissed toast, if any.
    #[must_use]
    pub fn dismiss(&mut self) -> Option<Toast> {
        let gone = self.current.take();
        self.current = self.queued.pop_front();
        gone
    }

    /// How many toasts are pending or on screen.
    #[must_use]
    pub fn len(&self) -> usize {
        usize::from(self.current.is_some()) + self.queued.len()
    }

    /// Whether no toast is pending or on screen.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// P6-X21 (delta review a2 F1): the unlock's note while a send the lock
/// left broadcasting is still out (the send forms stay frozen until it
/// lands; its "Sent …" toast or its error follows).
pub const SEND_STILL_RUNNING: &str = "Your payment is still being sent";

/// P6-X136: a notice for the command line only (a user without a wallet has
/// nothing to do about it): no toast.
fn is_cli_only_notice(w: &CoreWarning) -> bool {
    matches!(w, CoreWarning::Message(m) if m == rl_core::spv::NO_WATCHED_ADDRESSES_WARNING)
}

/// `Event::Warning` → toast (decision 2): `LowPeers` info, `Rescan` warning,
/// `ElectrumDisagreement` error (sticky until dismissed; P6-X113: a fast
/// restore that ran out of time is a plain warning, `is_slow_fallback`),
/// `Message` info
/// (a send's lone-peer caveat sticky, `is_send_caveat`; P6-X65: the
/// attach failure a warning),
/// `FinalityUnavailable` warning (Fable 017 D2 — one plain toast per
/// outage: receive detection runs, finality checks are off).
#[must_use]
pub fn warning_toast(w: &CoreWarning) -> Toast {
    match w {
        CoreWarning::LowPeers(n) => Toast {
            kind: ToastKind::Info,
            message: crate::i18n::tr_args("Few peers connected ({})", &[&n.to_string()]),
            sticky: false,
        },
        CoreWarning::Rescan(m) => Toast {
            kind: ToastKind::Warning,
            message: crate::i18n::tr_dyn(m),
            sticky: false,
        },
        CoreWarning::ElectrumDisagreement(_) if is_slow_fallback(w) => Toast {
            kind: ToastKind::Warning,
            message: crate::i18n::tr(scan_steps::SLOW_LINE).into_owned(),
            sticky: false,
        },
        // P6-X121: a history too long for a fast import — the P2P scan
        // takes over; the plain words, same treatment as the too-slow one.
        CoreWarning::ElectrumDisagreement(_) if is_history_too_large(w) => Toast {
            kind: ToastKind::Warning,
            message: crate::i18n::tr(HISTORY_TOO_LARGE_LINE).into_owned(),
            sticky: false,
        },
        // P6-X121: an exchange that broke off contradicts nothing.
        CoreWarning::ElectrumDisagreement(_) if is_exchange_failed(w) => Toast {
            kind: ToastKind::Warning,
            message: crate::i18n::tr(EXCHANGE_FAILED_LINE).into_owned(),
            sticky: false,
        },
        CoreWarning::ElectrumDisagreement(m) => Toast {
            kind: ToastKind::Error,
            message: crate::i18n::tr_dyn(m),
            sticky: true,
        },
        CoreWarning::Message(m) => Toast {
            // P6-X65: a wallet whose history cannot be opened is a warning,
            // not a note (Core sends it once per failing spell).
            kind: if m == rl_core::spv::ATTACH_FAILED_WARNING {
                ToastKind::Warning
            } else {
                ToastKind::Info
            },
            message: crate::i18n::tr_dyn(m),
            sticky: is_send_caveat(m),
        },
        CoreWarning::FinalityUnavailable { .. } => Toast {
            kind: ToastKind::Warning,
            message: crate::i18n::tr(
                "Instant and ChainLock checks are unavailable for now; payments still arrive.",
            )
            .into_owned(),
            sticky: false,
        },
    }
}

/// P6-X24 (the owner, 11-25, Q1 = A; delta a5NW Q1): Core's caveats after a
/// send that only one peer took or a peer rejected
/// ([`rl_core::broadcast::send_warnings`]): "… This payment may still go
/// through …" and "Sent to one peer only …". The user must not miss them
/// (a re-send could pay twice), so their toast stays until dismissed, like
/// [`wallet_file_changed_toast`]; a queued warning no longer replaces them
/// after 4 s. The texts stay Core's. P6-X61 (X53-d1 N2): the caution
/// sentence must END the message, in Core's two forms — the refusal that
/// kept its record ("… {MAY_STILL_GO_THROUGH}.") and the Unconfirmed
/// warning ("… {MAY_STILL_GO_THROUGH}. {COINS_RESERVED}") — so a text that
/// only quotes it (a peer's reason, say) is not one. P6-X79: a peer's
/// double-spend report ("Another transaction is spending the same coins …")
/// is one too, in Core's words. P6-L6: a message that is already in the
/// user's language counts by the same sentences in that language.
fn is_send_caveat(message: &str) -> bool {
    use rl_core::broadcast::{
        COINS_RESERVED, CONFLICT_WARNING, MAY_STILL_GO_THROUGH, ONE_PEER_WARNING,
    };
    let caution_ends = |m: &str| m.ends_with(MAY_STILL_GO_THROUGH);
    message == ONE_PEER_WARNING
        || message == CONFLICT_WARNING
        || message.strip_suffix('.').is_some_and(caution_ends)
        || message
            .strip_suffix(COINS_RESERVED)
            .and_then(|m| m.strip_suffix(". "))
            .is_some_and(caution_ends)
        || (crate::i18n::current_code() != "en"
            && (message.contains(&*crate::i18n::tr(MAY_STILL_GO_THROUGH))
                || message == crate::i18n::tr(ONE_PEER_WARNING)
                || message == crate::i18n::tr(CONFLICT_WARNING)))
}

/// P6-X17: the toast for a receive call Core refused with
/// `WalletFileChanged` (the stored addresses no longer match the keys): the
/// address list, the current or a new address, and Tools' destination list
/// and "Unused address". It
/// is Core's own sentence, the one the lock screen and the backup sheet show
/// ([`lock::unlock_error_message`]), and it stays until dismissed like those
/// lines do: a tampered wallet file is not a passing hiccup.
#[must_use]
pub fn wallet_file_changed_toast() -> Toast {
    Toast {
        kind: ToastKind::Error,
        message: lock::unlock_error_message(&CoreError::WalletFileChanged),
        sticky: true,
    }
}

/// A result from a `Core` call the VM fired; applied by [`AppVm::pump_results`].
pub enum VmResult {
    /// The outcome of a `Core::unlock` attempt (the lock screen).
    Unlock(Result<(), CoreError>),
    /// P6-V19a: `Core::lock_status`, read when the lock screen shows (the
    /// code box's hint and a saved code wait).
    LockStatus(rl_core::api::LockStatus),
    /// `Core::lock` finished (auto-lock or a manual lock).
    Lock,
    /// The outcome of `Core::create_wallet` (the onboarding create screen).
    Create(Result<WalletInfo, CoreError>),
    /// A `Core::check_words` result: the generation it belongs to + the
    /// check outcome (the onboarding restore screen).
    CheckWords(u32, Result<Result<(), WordError>, CoreError>),
    /// The outcome of `Core::restore_wallet` (the onboarding restore
    /// screen).
    Restore(Result<WalletInfo, CoreError>),
    /// The outcome of `Core::restore_wallet` (the onboarding import screen
    /// — WIF / xpub / dump-file source, P5-A2-3).
    Import(Result<WalletInfo, CoreError>),
    /// A `Core::settings` load for the services screen (P5-A2-3).
    SettingsLoad(Result<Settings, CoreError>),
    /// A `Core::set_settings` save from the services screen (P5-A2-3).
    SettingsSave(Result<(), CoreError>),
    /// A `Core::settings` load for the SETTINGS screen's services section
    /// (P5-B3-1b: the shared onboarding VM, re-read on every visit).
    SettingsServicesLoad(Result<Settings, CoreError>),
    /// A `Core::set_settings` save from the SETTINGS screen's services
    /// section (P5-B3-1b: the toggles round-trip through the shared VM).
    SettingsServicesSave(Result<(), CoreError>),
    /// A `Core::export_words` result from the security screen (P5-B3-2):
    /// the words arrive zeroized (closed lane) and move straight into the
    /// VM's zeroized storage.
    WordsExport(Result<Zeroizing<Vec<String>>, CoreError>),
    /// A `Core::change_password` result from the security screen (P5-B3-2).
    PasswordChange(Result<(), CoreError>),
    /// A `Core::set_ask_again` result from the security screen's switch
    /// prompt (P6-V19c): Core's new lock status, or the refusal.
    AskAgain(Result<rl_core::api::LockStatus, CoreError>),
    /// An `update_info` result from the About screen (P5-B3-2 decision 4):
    /// `None` = no info (the check is off or failed — the tag line stays
    /// hidden; metadata only, nothing is downloaded).
    UpdateCheck(Option<UpdateInfo>),
    /// One `Core::history` page landed (P5-B1-2): `asset_id` = `None` for the
    /// base/label views, `Some` for one held asset's history page.
    ActivityPage {
        /// The question generation the request was issued under (P6-V35,
        /// Fable 059: an answer to an older question is dropped).
        generation: u64,
        /// The asset context the page was loaded under (`None` = base view).
        asset_id: Option<String>,
        /// The page's rows (Core orders them; the VM sorts + dedupes).
        rows: Vec<TxSummary>,
    },
    /// A label re-read page (P5-FX-018): after a successful `set_label` the
    /// app re-fetches the first page of every view with loaded rows — a
    /// label write emits no `TxChanged`, so loaded rows refresh only from
    /// Core's own resolution. Refreshes loaded rows in place (no paging
    /// bookkeeping — unlike [`Self::ActivityPage`]).
    ActivityLabelRefresh {
        /// The asset context the page was re-read under (`None` = base view).
        asset_id: Option<String>,
        /// The re-read page's rows.
        rows: Vec<TxSummary>,
    },
    /// The activity aux fetch landed (P5-B1-2 decision 1): the futures locks
    /// (the countdowns), the held assets (the Assets view) and the kinds of
    /// transaction the wallet has ever had (the switches, P6-X142).
    ActivityAux {
        /// The futures locks (`Core::futures`).
        futures: Vec<FutureLock>,
        /// The held assets (`Core::assets`).
        assets: Vec<AssetBalance>,
        /// `Core::history_kinds` (`None`: the read failed, no change).
        kinds: Option<TxKinds>,
    },
    /// The activity aux fetch failed on the command thread (one toast).
    ActivityError,
    /// One history page failed on the command thread (P6-X48): the question
    /// generation and view it was asked under, so its in-flight count comes
    /// off — unlike [`Self::ActivityError`], the aux fetch's failure, which
    /// never counted a page.
    ActivityPageError {
        /// The question generation the request was issued under.
        generation: u64,
        /// The asset context the page was asked under (`None` = base view).
        asset_id: Option<String>,
    },
    /// The `Core::tx_detail` result landed (P5-B1-3): `None` = the ledger
    /// does not know the txid (the screen shows "not found").
    TxDetail {
        /// The detail, or `None` when the txid is unknown.
        detail: Option<TxDetail>,
    },
    /// The futures fetch landed (P5-B1-4): the ledger's future locks (each
    /// carrying its `FutureDirection` — the incoming/outgoing split, P6-FUT-1)
    /// and the tip (the height-countdown reference). P6-X130: plus the
    /// page's futures history.
    Futures {
        /// The ledger's future locks (`Core::futures`).
        locks: Vec<FutureLock>,
        /// The current tip height (`Core::snapshot`; 0 = no tip seen yet).
        tip: u32,
        /// P6-X130: the page's futures history — this wallet's type-7
        /// transactions (received AND sent futures), newest first, the
        /// newest [`crate::vm::futures::HISTORY_LIMIT`] (`Core::history` with
        /// `HistoryQuery { futures_history: true, .. }`).
        history: Vec<TxSummary>,
    },
    /// A futures `Core` call died on the command thread (one toast).
    FuturesError,
    /// P6-X76b: the futures locks behind the future badges (Home's recent
    /// rows, Activity, the transaction detail) landed. `None` = the read
    /// died on the command thread: the badges keep their last state (no
    /// toast — a background refresh the user never asked for).
    FutureBadges {
        /// The ledger's future locks (`Core::futures`), or `None`.
        locks: Option<Vec<FutureLock>>,
    },
    /// The settings currency persist landed (P5-B3-1 decision 2: the
    /// read-modify-write `Core::set_settings` of
    /// `ServicesSettings::fiat_currency`; a failure reverts the previous
    /// value and toasts).
    Currency(Result<(), CoreError>),
    /// The settings network save ran `CoreHandle::restart` (P5-B3-1
    /// decision 1): the new core comes up with the saved `CoreConfig`; the
    /// "Reconnecting…" line clears on the first `Sync` event (Fable 043) —
    /// and on the restart hook's snapshot flush (Fable 003: after a
    /// successful `restart`, the handle re-subscribes the pump and posts
    /// one snapshot flush, which carries `sync`, so the line clears even
    /// when no `Sync` event follows).
    NetworkRestart(Result<(), CoreError>),
    /// A `receive_address` result landed (P5-B2-1): the fresh unused address
    /// plus its QR symbol (encoded off the UI thread in the same command
    /// pass — P5-B0-5); `Err` keeps the previous state and toasts.
    Receive(Result<receive::ReceiveData, CoreError>),
    /// A "New address" press made no address (P6-X74): the wallet holds
    /// imported keys, so the screen shows this panel instead (the warning,
    /// or "this wallet can't make new addresses").
    ReceivePanel(receive::NewAddressPanel),
    /// The address copy finished (P5-B2-1 decision 2, pattern 25): the
    /// clipboard write ran on the command thread.
    ReceiveCopy(Result<(), ClipboardError>),
    /// The Receive payment-link copy finished (P6-V11, 062 item 9): "Payment
    /// link copied" / "Copy failed".
    LinkCopy(Result<(), ClipboardError>),
    /// A `Core::receive_addresses` page landed (P6-V11, Fable 015): `append`
    /// = a "Show more" page, else a reload from the top (`limit` rows asked).
    ReceiveList {
        page: Result<Vec<rl_core::api::ReceiveAddress>, CoreError>,
        limit: u32,
        append: bool,
    },
    /// A Receive label write finished (P6-V11, Fable 015: the label saves
    /// through `Core::set_label`).
    ReceiveLabel {
        address: rl_core::Address,
        label: Option<String>,
        result: Result<(), CoreError>,
    },
    /// The tx-detail txid row's copy finished (P6-UI2b, pattern 25): the
    /// FULL txid write ran on the command thread.
    TxidCopy(Result<(), ClipboardError>),
    /// P6-X132: a `Core::tx_detail` result for an OPEN row menu landed: the
    /// row's txid (a result for a different row, or one after the menu
    /// closed, is dropped by the pump) and the detail (`None` = unknown —
    /// Copy address stays greyed with no reason).
    RowMenuDetail {
        /// The row the fetch was for (the open flag's value at open time).
        txid: rl_core::Txid,
        /// The detail, or `None` when the ledger does not know the txid.
        detail: Option<TxDetail>,
    },
    /// P6-X132: the row menu's Copy-address / Copy-amount clipboard write
    /// finished on the command thread (`which` picks the toast words).
    RowMenuCopy {
        /// Copy address (the "Address copied" toast) or copy amount.
        which: row_menu::CopyWhich,
        result: Result<(), ClipboardError>,
    },
    /// The `Core::address_book` load landed (P5-B2-2 decision 2): the saved
    /// name + address pairs (book order). A corrupt book panics on the
    /// command thread — `flatten_result` turns that into a typed error here.
    AddressBook(Result<Vec<(Address, String)>, CoreError>),
    /// A book `Core::set_label` write finished (P5-B2-2): the pending
    /// write's outcome (`Err` keeps everything — one toast).
    BookWrite(Result<(), CoreError>),
    /// P6-X72: a "My addresses" page landed (`Core::receive_addresses`, the
    /// call Receive's list uses): `append` = a "Show more" page, else a
    /// reload from the top (`limit` rows asked).
    BookOwnList {
        page: Result<Vec<rl_core::api::ReceiveAddress>, CoreError>,
        limit: u32,
        append: bool,
    },
    /// P6-X72: a book copy finished — `mine` = my address ("My address
    /// copied"), else a contact's ("Contact address copied").
    BookCopy {
        mine: bool,
        result: Result<(), ClipboardError>,
    },
    /// A `Core::set_label` result for the tx detail's label edit (P5-B2-2
    /// decision 1, reworked by P5-FX-018): the write's outcome — on success
    /// the detail and the loaded history rows are RE-READ from Core (a
    /// label write emits no event, and Core resolves a row's label from its
    /// outputs, so nothing is patched in place).
    TxLabel {
        /// The write's outcome (`Err` keeps the edit open for a retry).
        result: Result<(), CoreError>,
    },
    /// The assets fetch landed (P5-A4-1, PLAN §7.2): the held balances and
    /// each asset's cached metadata source (the verified / unverified split
    /// — PLAN §6.8).
    Assets {
        /// The held assets (`Core::assets`).
        balances: Vec<AssetBalance>,
        /// Each asset's cached metadata source (`Core::asset_meta_source`);
        /// absent = no resolved row.
        sources: std::collections::HashMap<String, MetaSource>,
        /// P6-AS10: the assets this wallet owns (`Core::owned_assets`);
        /// `None` = the query failed (a locked wallet), the last list stays.
        owned: Option<Vec<asset_mint::OwnedRow>>,
        /// P6-X144: the page's "Recent activity" — this wallet's newest
        /// asset transactions (`Core::recent_assets`, newest first, capped
        /// at five).
        recent: Vec<TxDetail>,
        /// P6-X144: the tip height at the read (the rows' badge
        /// confirmation-count reference).
        tip: u32,
    },
    /// An assets `Core` call died on the command thread (one toast).
    AssetsError,
    /// P6-AS10: a `Core::draft_asset_mint` result landed: success opens the
    /// shared review sheet, a refusal shows under the page's Mint button.
    MintDraft {
        /// The asset the press was for (a stale result opens nothing).
        asset_id: String,
        /// The draft or the refusal.
        res: Box<Result<AssetMintDraft, CoreError>>,
    },
    /// A `Core::draft_asset_send` result landed (P5-A4-1b): success opens
    /// the shared review sheet (route 10), a failure toasts and unfreezes
    /// the form.
    AssetDraft(Result<Draft, CoreError>),
    /// An asset preview pipeline result landed (P5-A4-2, Fable 042): the
    /// selected asset's preview state (a stale result for a non-selected
    /// asset is dropped). The outcome is display-ready — no `CoreError`
    /// (the pipeline maps every expected error; only a command-thread
    /// panic escapes as `Failed`).
    AssetPreview {
        /// The asset id the result is for (a stale fetch is dropped).
        asset_id: String,
        /// The pipeline outcome (off, consent, image, no CID, failed).
        outcome: assets::PreviewOutcome,
    },
    /// A user-requested "Verify this asset" resolve landed (P5-FX-024b,
    /// Fable 024 item 2): `asset_id` is the asset the sheet asked for,
    /// `outcome` is the row's source or the failure text. The door's
    /// command-thread closure posts it here (an `Rc<AppVm>` is not `Send`).
    AssetVerify {
        /// The asset id the resolve is for (a stale result is dropped).
        asset_id: String,
        /// The resolve's outcome (a row's source, or a failure text).
        outcome: assets::ResolveOutcome,
    },
    /// An ASSET sheet's confirm succeeded (P5-A4-1b): the route already
    /// went Home (`finish_confirm` on the event-loop thread); this marker
    /// (the confirm closure is `Send`-constrained and cannot touch the
    /// `AppVm`) brings the router top back in line so a later result pump
    /// doesn't write the sheet route (10) again.
    ReviewSheetClosed,
    /// A send sheet opened (P5-FX-010): the plain flow's draft (route 10,
    /// `future = false`) or future rebuild (route 11) landed — the router
    /// pushes the sheet route on top of the form's, so the pump's
    /// `sync_all` writes the sheet route and Escape / cancel can pop back.
    SendSheetOpen {
        /// The future review screen (route 11) instead of the plain one.
        future: bool,
    },
    /// A send sheet closed (P5-FX-010): its cancel / Escape / a non-
    /// password confirm error — the router pops the sheet route (a no-op
    /// when the top isn't one) and the sheet's transient state drops.
    SendSheetClosed,
    /// P6-V19b: Core's lock status for the review sheet and the lock
    /// tooltip (the sheet's mode and the "Sending …" half).
    SpendStatus(Result<rl_core::api::LockStatus, CoreError>),
    /// P6-V19b: a confirm met a shut sending window (`SpendingWindowClosed`,
    /// or `SecondFactorRequired` — the code is needed): the sheet shows its
    /// box and the status is read again.
    SpendWindowShut {
        /// Core asked for the code (2FA on).
        code_required: bool,
    },
    /// A send confirmed (P5-FX-010): the completed flow leaves the form's
    /// route behind — the stack resets to `[Home]`, Home re-seeds, and the
    /// "Sent …" toast (first 8…last 8 of the txid) queues.
    SendConfirmed {
        /// The broadcast txid (the toast shows it shortened).
        txid: Txid,
    },
    /// A send-flow error toast (P5-FX-010): a draft or broadcast failure
    /// the send closures post (the queue shows it — a direct write could
    /// be hidden early by a later `sync_toast`).
    SendErrorToast(String),
    /// P6-X31-d1 (C4): a send landed whose sheet is no longer the one on
    /// screen (`send::land_confirm`'s belt). Only its "Sent …" toast shows;
    /// the route and the sheet on screen stay as they are.
    SendSentToast { txid: Txid },
    /// P6-X21 (delta review a2 F1): a confirm's result landed, whatever it
    /// was (`send::land_confirm` posts it last). A sheet left while the
    /// confirm ran unfreezes the send forms here.
    ConfirmLanded {
        /// The message of a refusal the sheet keeps
        /// (`send::keeps_sheet_open`), else `None`; toasted only when the
        /// sheet had been left.
        refusal: Option<String>,
    },
    /// A Home seed `Core::history` page landed (P5-FX-012 item 1): on Home
    /// entry / unlock / restore one call (limit 5) seeds Home's rows; the
    /// `TxChanged` flushes keep upserting from then on.
    HomeHistory(Vec<TxSummary>),
    /// P6-X80: `Core::held_sends` landed (read on Home entry): the
    /// question about an OLD backup's unconfirmed sends, or `None` (a failed
    /// read shows no card; the next Home entry reads again).
    HeldSends(Option<rl_core::api::HeldSends>),
    /// P6-X80: `Core::answer_held_sends` landed.
    HeldSendsAnswered(Result<(), CoreError>),
    /// A price lookup landed (P5-FX-012 item 2; P6-X39): lookups off hide
    /// the fiat lines (PLAN §6.10); on without a price, Home shows `≈ —`;
    /// a price feeds the Home line and the Send form's fiat line alike.
    /// `epoch` is the price epoch the lookup went out in: a lookup issued
    /// before a currency change lands stale and is dropped.
    FiatPrice {
        epoch: u64,
        reply: price::PriceReply,
    },
    /// A Tools card door result (P6-V26): a plan, the confirm, a status
    /// poll, Stop, the destination list or the unused address.
    Tools(tools::ToolsResult),
    /// A create-asset card door result (P6-AS9a): the owner picker's rows
    /// or the review's draft (a refusal shows inline on the form).
    AssetCreate(asset_create::AssetCreateResult),
    /// A two-step unlock answer (P6-V21): the setup page, Turn off, or
    /// the lock-reset form.
    SecondFactor(second_factor::SfResult),
    /// The Tools backup section or the restore-from-backup screen
    /// (P6-V26b): the two-step hint, a backup, a restore (redacted Debug).
    Backup(backup::BackupResult),
    /// The Tools export sheet (P6-V46): the count line, the Save dialog's
    /// answer, the written file (redacted Debug).
    Export(export::ExportResult),
    /// The import form's dump-file Open dialog (P6-X145): the answer
    /// (`Some(path)` / cancel) — redacted Debug (the dump's NAME may carry
    /// secrets; nothing is logged).
    ImportChoose(Option<std::path::PathBuf>),
    /// The Tools "Smartnode collateral" list (P6-X88).
    Collateral(collateral::CollateralResult),
    /// A Next draft failed (`send::post_draft_failure`): its message, and
    /// for a send refused as too large (P6-V26, finding 026 part b) the
    /// form's "Open Input Consolidation" offer. `epoch` is the send count
    /// its Next read: the pump shows neither once the form has moved past
    /// it (P6-X47, P6-X31-d2 C2).
    SendDraftFailed {
        epoch: u64,
        message: String,
        too_large: bool,
    },
}

/// A book contact picked for Send (P5-B2-2 decision 2): the display
/// address and the contact name. Recorded by [`AppVm::use_book_contact`]
/// when a book row's Send fires; the Send screen pre-fills its address
/// field from it (the send card reads it off the app VM).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendRecipient {
    /// The address in its display form (the wallet chain's params).
    pub address: String,
    /// The contact's name (the book's label for the address).
    pub name: String,
}

impl fmt::Debug for VmResult {
    /// Closed lane (P5-A2-1 decision 2): a successful `Create` carries the
    /// seed words inside the `WalletInfo` — they are never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlock(res) => write!(f, "Unlock({res:?})"),
            Self::LockStatus(st) => write!(f, "LockStatus({st:?})"),
            Self::Lock => f.write_str("Lock"),
            Self::Create(Ok(_info)) => f.write_str("Create(Ok(WalletInfo{redacted}))"),
            Self::Create(Err(e)) => write!(f, "Create(Err({e:?}))"),
            Self::CheckWords(_, res) => write!(f, "CheckWords({res:?})"),
            Self::Restore(Ok(_info)) => f.write_str("Restore(Ok(WalletInfo{redacted}))"),
            Self::Restore(Err(e)) => write!(f, "Restore(Err({e:?}))"),
            Self::Import(Ok(_info)) => f.write_str("Import(Ok(WalletInfo{redacted}))"),
            Self::Import(Err(e)) => write!(f, "Import(Err({e:?}))"),
            Self::SettingsLoad(res) => write!(f, "SettingsLoad({res:?})"),
            Self::SettingsSave(res) => write!(f, "SettingsSave({res:?})"),
            Self::SettingsServicesLoad(res) => {
                write!(f, "SettingsServicesLoad({res:?})")
            }
            Self::SettingsServicesSave(res) => {
                write!(f, "SettingsServicesSave({res:?})")
            }
            Self::WordsExport(res) => match res {
                // Closed lane: the WORDS NEVER print — only their count.
                Ok(words) => write!(f, "WordsExport(Ok({} words))", words.len()),
                Err(e) => write!(f, "WordsExport(Err({e}))"),
            },
            Self::PasswordChange(res) => write!(f, "PasswordChange({res:?})"),
            Self::AskAgain(res) => write!(f, "AskAgain({res:?})"),
            Self::UpdateCheck(info) => write!(f, "UpdateCheck({info:?})"),
            Self::Currency(res) => write!(f, "Currency({res:?})"),
            Self::NetworkRestart(res) => write!(f, "NetworkRestart({res:?})"),
            Self::ActivityPage { asset_id, rows, .. } => write!(
                f,
                "ActivityPage {{ asset_id: {asset_id:?}, rows: {} }}",
                rows.len()
            ),
            Self::ActivityLabelRefresh { asset_id, rows } => write!(
                f,
                "ActivityLabelRefresh {{ asset_id: {asset_id:?}, rows: {} }}",
                rows.len()
            ),
            Self::ActivityAux {
                futures, assets, ..
            } => write!(
                f,
                "ActivityAux {{ futures: {}, assets: {} }}",
                futures.len(),
                assets.len()
            ),
            Self::ActivityError => f.write_str("ActivityError"),
            Self::ActivityPageError {
                generation,
                asset_id,
            } => write!(
                f,
                "ActivityPageError {{ generation: {generation}, asset_id: {asset_id:?} }}"
            ),
            Self::TxDetail { detail } => write!(f, "TxDetail {{ detail: {detail:?} }}"),
            Self::Futures {
                locks,
                tip,
                history,
            } => {
                write!(
                    f,
                    "Futures {{ locks: {}, tip: {}, history: {} }}",
                    locks.len(),
                    tip,
                    history.len()
                )
            }
            Self::FuturesError => f.write_str("FuturesError"),
            Self::FutureBadges { locks } => write!(
                f,
                "FutureBadges {{ locks: {:?} }}",
                locks.as_ref().map(Vec::len)
            ),
            Self::Receive(Ok(data)) => write!(f, "Receive(Ok({:?}))", data.address),
            Self::Receive(Err(e)) => write!(f, "Receive(Err({e:?}))"),
            Self::ReceivePanel(p) => write!(f, "ReceivePanel({p:?})"),
            Self::ReceiveCopy(res) => write!(f, "ReceiveCopy({res:?})"),
            Self::LinkCopy(res) => write!(f, "LinkCopy({res:?})"),
            Self::ReceiveList {
                page: Ok(rows),
                append,
                ..
            } => write!(f, "ReceiveList(Ok({} rows), append={append})", rows.len()),
            Self::ReceiveList { page: Err(e), .. } => write!(f, "ReceiveList(Err({e:?}))"),
            Self::ReceiveLabel { result, .. } => write!(f, "ReceiveLabel({result:?})"),
            Self::TxidCopy(res) => write!(f, "TxidCopy({res:?})"),
            Self::RowMenuDetail { txid, .. } => write!(f, "RowMenuDetail({txid})"),
            Self::RowMenuCopy { which, result } => {
                write!(f, "RowMenuCopy({which:?}, {result:?})")
            }
            Self::AddressBook(Ok(rows)) => write!(f, "AddressBook(Ok({} rows))", rows.len()),
            Self::AddressBook(Err(e)) => write!(f, "AddressBook(Err({e:?}))"),
            Self::BookWrite(res) => write!(f, "BookWrite({res:?})"),
            Self::BookOwnList {
                page: Ok(rows),
                append,
                ..
            } => write!(f, "BookOwnList(Ok({} rows), append={append})", rows.len()),
            Self::BookOwnList { page: Err(e), .. } => write!(f, "BookOwnList(Err({e:?}))"),
            Self::BookCopy { mine, result } => write!(f, "BookCopy(mine={mine}, {result:?})"),
            Self::TxLabel { result } => write!(f, "TxLabel {{ result: {result:?} }}"),
            Self::Assets {
                balances,
                sources,
                owned,
                recent,
                tip,
            } => write!(
                f,
                "Assets {{ balances: {}, sources: {}, owned: {:?}, recent: {}, tip: {tip} }}",
                balances.len(),
                sources.len(),
                owned.as_ref().map(Vec::len),
                recent.len(),
            ),
            Self::MintDraft { asset_id, res } => match res.as_ref() {
                Ok(_draft) => write!(f, "MintDraft({asset_id}, Ok(AssetMintDraft{{redacted}}))"),
                Err(e) => write!(f, "MintDraft({asset_id}, Err({e:?}))"),
            },
            Self::AssetsError => f.write_str("AssetsError"),
            Self::AssetDraft(Ok(_draft)) => f.write_str("AssetDraft(Ok(Draft{redacted}))"),
            Self::AssetDraft(Err(e)) => write!(f, "AssetDraft(Err({e:?}))"),
            Self::AssetPreview { asset_id, outcome } => {
                write!(
                    f,
                    "AssetPreview {{ asset_id: {asset_id}, outcome: {outcome:?} }}"
                )
            }
            Self::AssetVerify { asset_id, outcome } => {
                write!(
                    f,
                    "AssetVerify {{ asset_id: {asset_id}, outcome: {outcome:?} }}"
                )
            }
            Self::ReviewSheetClosed => f.write_str("ReviewSheetClosed"),
            Self::SendSheetOpen { future } => write!(f, "SendSheetOpen {{ future: {future} }}"),
            Self::SendSheetClosed => f.write_str("SendSheetClosed"),
            Self::SpendStatus(r) => write!(f, "SpendStatus(ok: {})", r.is_ok()),
            Self::SpendWindowShut { code_required } => {
                write!(f, "SpendWindowShut {{ code_required: {code_required} }}")
            }
            Self::SendConfirmed { txid } => write!(f, "SendConfirmed {{ txid: {txid} }}"),
            Self::SendErrorToast(m) => write!(f, "SendErrorToast({m})"),
            Self::SendSentToast { txid } => write!(f, "SendSentToast {{ txid: {txid} }}"),
            Self::ConfirmLanded { refusal } => {
                write!(f, "ConfirmLanded {{ refusal: {refusal:?} }}")
            }
            Self::HomeHistory(rows) => write!(f, "HomeHistory({} rows)", rows.len()),
            Self::HeldSends(held) => write!(f, "HeldSends({held:?})"),
            Self::HeldSendsAnswered(res) => write!(f, "HeldSendsAnswered({res:?})"),
            Self::FiatPrice { epoch, reply } => {
                // The price value is fine to show (not a secret).
                write!(f, "FiatPrice {{ epoch: {epoch}, reply: {reply:?} }}")
            }
            Self::Tools(r) => write!(f, "Tools({r:?})"),
            Self::AssetCreate(r) => write!(f, "AssetCreate({r:?})"),
            Self::SecondFactor(r) => write!(f, "SecondFactor({r:?})"),
            Self::Backup(r) => write!(f, "Backup({r:?})"),
            Self::Export(r) => write!(f, "Export({r:?})"),
            Self::ImportChoose(Some(_)) => f.write_str("ImportChoose(chosen path)"),
            Self::ImportChoose(None) => f.write_str("ImportChoose(cancel)"),
            Self::Collateral(r) => write!(f, "Collateral({r:?})"),
            Self::SendDraftFailed {
                epoch,
                message,
                too_large,
            } => write!(
                f,
                "SendDraftFailed {{ epoch: {epoch}, message: {message}, too_large: {too_large} }}"
            ),
        }
    }
}

/// The app view model (P5-A1-2 decisions 1–3): the router stack, the toast
/// queue and the lock/auto-lock state. Everything here runs on the Slint
/// thread; `Core` calls go through [`CoreHandle`] (P5-A1-1) and their results
/// come back through a channel that [`AppVm::pump_results`] drains.
pub struct AppVm {
    app: Rc<App>,
    router: router::RouterVm,
    toasts: ToastQueue,
    /// The screen sections' sync state (Fable 022 item 4): `sync_all`
    /// writes a section's global only when its source changed since the
    /// last pass (dirty) or the section's screen is current — an unrelated
    /// result no longer rewrites every onboarding global.
    sections: Sections,
    lock: lock::LockVm,
    /// The onboarding create flow (P5-A2-1: name+password → words → verify).
    onboarding_create: onboarding_create::OnboardingCreateVm,
    /// The onboarding restore flow (P5-A2-2: words/passphrase, birthday,
    /// Private vs Fast, cancel).
    onboarding_restore: onboarding_restore::OnboardingRestoreVm,
    /// The onboarding import flow (P5-A2-3: dump file / WIF / xpub source).
    onboarding_import: onboarding_import::OnboardingImportVm,
    /// The onboarding outbound-services screen (P5-A2-3: PLAN §6.10
    /// toggles; comes after create/restore/import).
    onboarding_services: onboarding_services::OnboardingServicesVm,
    /// The startup `CoreConfig` (main hands it over): the base for a Fast
    /// restore restart — Electrum on + the gui.toml servers (decision 2).
    base_config: Option<CoreConfig>,
    /// P5-FX-014 (Fable 014): when the last `check_words` fired (`None` =
    /// never) — a keystroke within 150 ms of it skips its check instead.
    words_check_last: Option<Instant>,
    /// A `check_words` was skipped by that 150 ms debounce:
    /// [`Self::pump_results`] retries it (the trailing edge) so the final
    /// phrase is always validated.
    words_check_throttled: bool,
    /// The home screen state (P5-B1-1): balances, sync pill, recent rows.
    home: home::HomeVm,
    /// The activity screen state (P5-B1-2): the paged history list, filters,
    /// futures countdowns and asset rows.
    activity: activity::ActivityVm,
    /// The tx detail screen state (P5-B1-3): the selected txid, the
    /// `Core::tx_detail` result, the tip and the gui.toml settings.
    tx_detail: tx_detail::TxDetailVm,
    /// P6-X132: the right-click row menu's state (the open row's txid, the
    /// open point, the copy items' states). One global (`RowMenu`) serves
    /// every row screen, so the state lives on the AppVm, not per screen.
    row_menu: row_menu::RowMenuState,
    /// P6-X132: a row menu's "Edit label" / "View in explorer" was chosen:
    /// the tx to act on once its detail lands (the editor opens / the link
    /// fires — the same paths the transaction page uses). `None` = none.
    row_menu_edit_label_pending: Option<Txid>,
    row_menu_explorer_pending: Option<Txid>,
    /// The futures screen state (P5-B1-4): the ledger's future locks, the
    /// creating-tx nets (the incoming/outgoing split), the tip and the wall
    /// clock.
    futures: futures::FuturesVm,
    /// The settings screens' state (P5-B3-1): the currency picker, explorer
    /// links, the theme (the settings root) and the network & peers screen
    /// (peers line, SOCKS5, Electrum, the restart in flight).
    settings: settings::SettingsVm,
    /// P6-V31: Settings → Network's refused-certificate line and its
    /// "Trust the new certificate" confirm step (the data dir's pin file).
    cert_pins: settings_network::CertPinVm,
    /// The security screen state (P5-B3-2): show words (the backup) and the
    /// password change (decisions 1–2).
    security: settings_security::SettingsSecurityVm,
    /// The About screen state (P5-B3-2): the version, the latest-release
    /// tag and its gated release-notes link (decision 4).
    about: about::AboutVm,
    /// P6-X89: the About screen's browser launcher — the SAME seam the tx
    /// detail's explorer links use (`tx_detail::spawn_browser` in
    /// production, the UI tests' recorder via `set_about_opener`).
    about_opener: Box<tx_detail::BrowserOpener>,
    /// The receive screen state (P5-B2-1): the current unused address, its
    /// QR symbol and the in-flight `receive_address` flag.
    receive: receive::ReceiveVm,
    /// The address book screen state (P5-B2-2 decision 2): the saved
    /// name + address rows through `Core::address_book`, the add/edit form
    /// and the pending `set_label` write.
    address_book: address_book::AddressBookVm,
    /// The Send screen's picked recipient (P5-B2-2 decision 2): set by a
    /// book row's Send (`use_book_contact`), consumed when the Send screen
    /// is entered ([`Self::enter_send`] — the form pre-fills its address
    /// field from it; the pick is used once).
    send_recipient: Option<SendRecipient>,
    /// P6-X76a: the next entry to Send is the Futures page's "Send a
    /// future" ([`Self::send_future`]); [`Self::enter_send`] consumes it.
    /// Every other entry to Send opens the plain form.
    send_as_future: bool,
    /// The last price lookup was issued at (P5-FX-012 item 2): Home / Send
    /// look again only when this is older than [`PRICE_REFRESH`] after a
    /// price — Core already caches the price for 5 min, so a faster cadence
    /// would only re-read its own cache — or [`PRICE_RETRY`] after a failed
    /// lookup (P6-X39). `None` = due now (not looked up yet this run, or the
    /// wallet's price settings just changed).
    price_fetch_at: Option<Instant>,
    /// P6-X39: the last lookup found no price while lookups are on (the
    /// next one is due after [`PRICE_RETRY`], not [`PRICE_REFRESH`]).
    price_failed: bool,
    /// P6-X134: the last price that came back, and when ([`PRICE_KEEP`]).
    price_kept: Option<(Instant, rl_core::api::FiatPrice)>,
    /// P6-X39: bumped when the wallet's price settings change; a lookup
    /// carries the epoch it went out in, and an older one is dropped when it
    /// lands (the two Core lanes may answer out of order).
    price_epoch: u64,
    /// P6-X39: the price lookup ([`price::core_price_source`]; tests and the
    /// shots swap in a fake with [`AppVm::set_price_source`]).
    price_source: price::PriceSource,
    /// The assets screen state (P5-A4-1): the held balances, each asset's
    /// metadata source and the selected asset (the detail screen).
    assets: assets::AssetsVm,
    /// The shared review VM the asset send opens (P5-A4-1b): `main` binds
    /// it after `wire_send`; the `VmResult::AssetDraft` pump path applies
    /// the draft to it.
    asset_review: Option<Arc<Mutex<send::ReviewVm>>>,
    /// The create-asset form (P6-AS9a): the fields with their live checks,
    /// the owner / Mint-to pickers and the review request (the door is
    /// inside the VM — Core in production, a fake in the tests).
    asset_create: asset_create::AssetCreateVm,
    /// The send form VM (P5-B2-F2): `wire_send` binds it after creating
    /// it; the enter hook ([`Self::enter_send`]) applies a picked contact
    /// to it (the rest of the draft stays — P5-B2-F3).
    send_vm: Option<Arc<Mutex<send::SendVm>>>,
    /// The asset-preview door (P5-A4-2, Fable 042): production is the
    /// process `CoreHandle` (`assets::AssetCoreDoor`); the headless UI and
    /// live tests inject a fake. `None` = node-less test: row opens keep
    /// the detail, no preview fetch is issued.
    preview_door: Option<Arc<dyn assets::PreviewDoor>>,
    /// The wallet handle (`None` in node-less UI tests).
    handle: Option<CoreHandle>,
    /// A test clipboard (P6-V11, pattern 25): when set, the Receive copies
    /// write through it on the UI thread instead of `ArboardClipboard` on
    /// the command thread — so a UI test can press the real copy controls
    /// and read what was written. Production never sets it.
    test_clipboard: Option<Box<dyn Clipboard>>,
    /// An assets fetch is on the command thread (P6-FSHOTS-F1a).
    assets_in_flight: bool,
    /// A refresh was asked for while that fetch was in flight.
    assets_stale: bool,
    /// Assets refreshes asked for this run (see [`AppVm::assets_refreshes`]).
    assets_refreshes: u64,
    /// P6-V10: `send_sheet_cancelled` runs this run (see
    /// [`AppVm::sheet_cancel_count`]).
    sheet_cancels: u64,
    /// P6-V19b: the sending window as the review sheet and the lock
    /// tooltip show it (Core's lock status + a local deadline).
    spend: spend_window::SpendWindowVm,
    /// P6-V10: `Core::lock` requests this run, timer and manual (see
    /// [`AppVm::core_lock_requests`]).
    core_lock_requests: u64,
    /// The idle limit from gui.toml's `auto_lock_minutes` (default 10).
    auto_lock: Duration,
    /// When the last user activity happened (button presses, typing, Escape).
    last_activity: Instant,
    /// The wall-clock stamp of the last activity (P6-F006 item 5). The
    /// monotonic `last_activity` pauses while the machine suspends on Linux,
    /// so a laptop closed all night would wake up with only part of its idle
    /// budget used. The wall clock advances through suspend; comparing the
    /// two lets `on_auto_lock_tick` lock at once when the wall clock jumped
    /// forward past the limit between ticks.
    last_activity_wall: SystemTime,
    /// P6-V19a (finding 011 "The timer"): both clocks at the last auto-lock
    /// tick — a gap between two ticks that the machine slept through (over
    /// [`RESUME_LOCK_GAP`]) locks at once, whatever the idle limit.
    last_tick: Instant,
    last_tick_wall: SystemTime,
    results_tx: mpsc::Sender<VmResult>,
    results_rx: mpsc::Receiver<VmResult>,
    /// P6-V01 (Fable 009): the route the last [`Self::sync_all`] wrote —
    /// a route change wipes the password boxes of the screen left behind.
    synced_route: Screen,
    /// P6-V01 (Fable 001): the auto-lock text last written into its box.
    /// The box reports through a deferred `changed value` handler, so a
    /// sync between a keystroke and that handler would write the VM's
    /// older text under the cursor; the field is written only when the VM
    /// text moved (a gui.toml seed, a revert) — never as an echo.
    auto_lock_pushed: Option<String>,
    /// P6-V01: the SOCKS5 / Electrum texts last written into their boxes
    /// (the same rule as `auto_lock_pushed`).
    net_pushed: (Option<String>, Option<String>),
    /// P6-V20 (finding 064 item 7): the password typed for the unlock in
    /// flight fails today's rule (judged before the field clears). Memory
    /// only — nothing about a password's strength is written anywhere.
    unlock_weak: bool,
    /// P6-X04 (finding 119): a send confirmed while the lock screen was up.
    /// The lock screen stays; the next unlock lands on Home with the
    /// "Sent …" toast. Only the txid (public) is kept.
    sent_while_locked: Option<Txid>,
    /// P6-X21 (delta review a2 F1): a review sheet was left (a lock, Home,
    /// Escape) while its Confirm was still in flight. Both send forms stay
    /// frozen until [`VmResult::ConfirmLanded`]; an unlock meanwhile says
    /// the payment is still being sent.
    left_while_sending: bool,
    /// P6-AS9b (tests, shots): the scan state [`Self::mint_synced`] reads
    /// (`None` = Core's).
    scan_state_seam: Option<Option<rl_core::spv::ScanState>>,
    /// P6-X153: the wallet's first scan runs (Core refuses sends and
    /// creates), as the screens were last told; and a test's own answer.
    first_scan: bool,
    first_scan_seam: Option<bool>,
    /// P6-X31-d1 (C2): the asset form's own draft was still out when a
    /// sheet was left while sending. That draft's result frees the asset
    /// form, not the left send's ([`Self::confirm_landed`]): freed early, a
    /// second asset Send would record a new context and the old draft
    /// would land on its sheet under the wrong asset name and decimals.
    asset_draft_out: bool,
    /// P6-X31 (fix-check a2 Fable F2): the refusal of a send left by a lock
    /// (a wrong password or code, the window shut) that landed while the
    /// lock screen was up. Its toast shows after the next unlock; a lock
    /// reset drops it. Only the message (no secret) is kept.
    refusal_while_locked: Option<String>,
    /// P6-X04 (finding 121): Show-words results still on their way whose
    /// request was dropped (the wallet locked, or Security was opened
    /// again); each one is thrown away when it lands.
    stale_words_results: u32,
    /// P6-X13 item 2: the wallet locked while a Save dialog (the backup's or
    /// the export's) was open — its answer is dropped; the next unlock
    /// says so once ([`file_dialog::LOCKED_WHILE_SAVING`]).
    save_lost_to_lock: bool,
    /// P6-X13 item 1: the app's data folder (gui.toml's, from
    /// [`AppVm::apply_gui_config`]); no Save goes inside it.
    data_dir: Option<std::path::PathBuf>,
    /// P6-V20: the weak-password notice has been shown (once per run).
    weak_notice_shown: bool,
    /// P6-V41b (finding 069 item 1): Home global writes this run — a test
    /// hook ([`AppVm::home_syncs`]): flushes on another screen write none.
    home_syncs: u64,
    /// P6-X76b: a future-badge read (`Core::futures`) is in flight.
    badges_in_flight: bool,
    /// P6-X76b: a wallet change asked for a badge read inside
    /// [`FUTURE_BADGE_GAP`] (or while one was in flight); the tick serves it.
    badges_due: bool,
    /// P6-X76b: when the last badge read was issued.
    badges_last: Option<Instant>,
    /// P6-V41b: Send form syncs the AppVm ran this run (a balance flush, a
    /// price, a Send route shown) — a test hook ([`AppVm::send_syncs`]).
    send_syncs: u64,
    /// P6-V41b: a flush or a price moved the Send VM while no Send route was
    /// shown; the next `sync_all` on a Send route pushes it, once.
    send_dirty: bool,
    /// P6-V41b (finding 069 item 7): the month the restore screen's month
    /// list was built for — the list is constant for a month, so it is
    /// built once instead of on every `sync_all` pass.
    restore_months_for: Option<onboarding_restore::Month>,
    /// P6-V41b: how many times that list was built — a test hook.
    restore_months_builds: u32,
    /// P7-S3: the month the import form's month list was built for (the
    /// same once-per-month rule; the import's own VM keeps its own clock).
    import_months_for: Option<onboarding_restore::Month>,
    /// P6-X118: a first-scan screen that ended told its fallback in a toast;
    /// Core's warning of the same is then not shown ([`AppVm::tell_fallback`]).
    fallback_told: bool,
    /// Test seam: what Core does beside the sync lines (`None` = its slots).
    scan_context: Option<onboarding_restore::ScanContext>,
    /// P6-V41b (finding 069 item 2): the back-off of the onboarding services
    /// screen's settings autoload, counted in pump passes.
    services_retry: LoadRetry,
    /// P6-V41b: the same back-off for the Settings screen's autoload.
    settings_retry: LoadRetry,
    /// P6-V41b: `Core::settings` loads the two autoloads issued this run —
    /// a test hook ([`AppVm::settings_loads`]).
    settings_loads: u64,
    /// The Tools screen's Input consolidation card (P6-V26).
    tools: tools::ToolsVm,
    /// The card's Core door (`None` without a node; tests hand in a fake
    /// through [`AppVm::set_tools_door`]).
    tools_door: Option<Arc<dyn tools::ToolsDoor>>,
    /// Two-step unlock: the setup page, the reset form, the nudge (P6-V21).
    second_factor: second_factor::SecondFactorVm,
    /// The Tools page's "Back up the wallet file (encrypted)" (P6-V26b).
    backup: backup::BackupVm,
    /// The welcome screen's "Restore from a backup file" form (P6-V26b).
    restore_backup: backup::RestoreBackupVm,
    /// The Tools page's "Smartnode collateral" list (P6-X88).
    collateral: collateral::CollateralVm,
    /// The system's Save/Open dialogs (P6-V48): [`file_dialog::NoDialog`]
    /// until `bootstrap` installs [`file_dialog::RfdDialog`]; the tests
    /// install a [`file_dialog::ScriptedDialog`] ([`AppVm::set_file_dialog`]).
    file_dialog: Box<dyn file_dialog::FileDialog>,
    /// The Tools page's "Export transactions" sheet (P6-V46).
    export: export::ExportVm,
    /// Where the export reads the wallet's transactions:
    /// [`export::CoreSource`]; the tests install an [`export::FixedSource`].
    export_source: Box<dyn export::ExportSource>,
    /// The export's pinned time zone (P6-V46 seam; the tests pin a fixed
    /// zone with [`AppVm::set_export_zone`]). `None` — the app — reads
    /// [`export::effective_zone`] at each use (P6-V46b: Settings → Time).
    export_zone: Option<std::sync::Arc<dyn export::ExportZone>>,
}

/// P6-V41b (finding 069 item 2): the retry back-off of a settings autoload
/// that keeps failing (no wallet yet, a Core error). It counts pump passes —
/// the 200 ms tick — never the wall clock: after the n-th failure in a row
/// the next try waits 2^n passes, capped at [`LoadRetry::CAP`]. A success,
/// a new wallet (create / restore / import finished) or a fresh visit of
/// the screen starts over with an immediate try.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LoadRetry {
    /// Failures in a row since the last success or reset.
    failures: u32,
    /// Pump passes left before the next try.
    wait: u32,
}

impl LoadRetry {
    /// The longest wait: 50 passes, 10 s at the 200 ms tick.
    const CAP: u32 = 50;

    /// One pump pass: true when a load may go out now (the wait ran out);
    /// otherwise the wait shrinks by one pass.
    fn ready(&mut self) -> bool {
        if self.wait == 0 {
            true
        } else {
            self.wait -= 1;
            false
        }
    }

    /// A load failed: wait 2, 4, 8, … passes (capped) before the next.
    fn failed(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.wait = 1u32
            .checked_shl(self.failures)
            .unwrap_or(u32::MAX)
            .min(Self::CAP);
    }

    /// A success or a fresh start: the next load goes out at once.
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// One screen section's [`AppVm::sync_all`] state (Fable 022 item 4):
/// whether its source sub-VM changed since the last pass (dirty), and how
/// many times `sync_all` wrote its global — the counter the dirty-flag
/// tests assert on (`AppVm::section_writes`).
#[derive(Default)]
struct SectionSync {
    /// The source changed since the last write (a user action dirties
    /// every section; a result path marks only what it touched).
    dirty: bool,
    /// How many times `sync_all` wrote this section's global.
    writes: u32,
}

/// The screen sections [`AppVm::sync_all`] may write, and their sync
/// state (Fable 022 item 4). Security and About are not here: their syncs
/// run directly from their own callbacks and pump arms, never through
/// `sync_all`. Settings covers BOTH settings screens (one VM feeds both
/// globals); assets covers the Assets and AssetDetail screens (one VM).
#[derive(Default)]
struct Sections {
    lock: SectionSync,
    onboarding_create: SectionSync,
    onboarding_restore: SectionSync,
    onboarding_import: SectionSync,
    onboarding_services: SectionSync,
    home: SectionSync,
    toast: SectionSync,
    activity: SectionSync,
    tx_detail: SectionSync,
    futures: SectionSync,
    settings: SectionSync,
    receive: SectionSync,
    address_book: SectionSync,
    assets: SectionSync,
}

impl Sections {
    /// A user action may mirror ANY section (Escape alone touches toasts,
    /// the router, security and create), so it dirties all of them. Result
    /// paths (`pump_results`, `handle_flush`) never go through this — they
    /// mark only the section(s) they actually touched, so an unrelated
    /// result rewrites nothing.
    fn dirty_all(&mut self) {
        self.lock.dirty = true;
        self.onboarding_create.dirty = true;
        self.onboarding_restore.dirty = true;
        self.onboarding_import.dirty = true;
        self.onboarding_services.dirty = true;
        self.home.dirty = true;
        self.toast.dirty = true;
        self.activity.dirty = true;
        self.tx_detail.dirty = true;
        self.futures.dirty = true;
        self.settings.dirty = true;
        self.receive.dirty = true;
        self.address_book.dirty = true;
        self.assets.dirty = true;
    }
}

/// The per-section write counters exposed for the dirty-flag tests: one
/// counter per section of the screen sync table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionWrites {
    /// The Lock screen.
    pub lock: u32,
    /// The onboarding-create screen.
    pub onboarding_create: u32,
    /// The onboarding-restore screen.
    pub onboarding_restore: u32,
    /// The onboarding-import screen.
    pub onboarding_import: u32,
    /// The onboarding-services screen.
    pub onboarding_services: u32,
    /// The Home screen.
    pub home: u32,
    /// The toast slot (no screen of its own).
    pub toast: u32,
    /// The Activity screen.
    pub activity: u32,
    /// The tx-detail screen.
    pub tx_detail: u32,
    /// The Futures screen.
    pub futures: u32,
    /// The settings screens (Settings + SettingsNetwork).
    pub settings: u32,
    /// The Receive screen.
    pub receive: u32,
    /// The Address-book screen.
    pub address_book: u32,
    /// The Assets screens (Assets + AssetDetail).
    pub assets: u32,
}

/// P6-X63b: the Electrum warning a fast restore that reached no server
/// emits (`rl_core::spv::ELECTRUM_UNREACHABLE`): the P2P scan runs instead
/// and the first-scan screen says so in one plain line.
#[must_use]
pub fn is_unreachable_fallback(w: &CoreWarning) -> bool {
    matches!(w, CoreWarning::ElectrumDisagreement(d)
        if d.starts_with(rl_core::spv::ELECTRUM_UNREACHABLE))
}

/// P6-X113: the fallback warning of a fast restore that ran out of time
/// (`rl_core::spv::ELECTRUM_TOO_SLOW`): nobody disagreed, the P2P scan just
/// takes over, so the toast says that in plain words.
#[must_use]
pub fn is_slow_fallback(w: &CoreWarning) -> bool {
    matches!(w, CoreWarning::ElectrumDisagreement(d)
        if d.starts_with(rl_core::spv::ELECTRUM_TOO_SLOW))
}

/// P6-X121: the fallback warning of a fast restore a server refused because
/// the wallet's history is too long for a fast import (`rl_core::spv::
/// HISTORY_TOO_LARGE`): the P2P scan takes over — slower, more private.
#[must_use]
pub fn is_history_too_large(w: &CoreWarning) -> bool {
    matches!(w, CoreWarning::ElectrumDisagreement(d)
        if d.starts_with(rl_core::spv::HISTORY_TOO_LARGE))
}

/// P6-X121: the toast's line for [`is_history_too_large`] (a Warning, not
/// sticky, the same treatment as the too-slow fallback).
pub const HISTORY_TOO_LARGE_LINE: &str = "This wallet has too many payments for a Fast import. \
     Using the peer-to-peer network instead (slower, more private).";

/// P6-X121: the fallback warning of a fast restore whose exchange broke off
/// (a dropped connection, a reply that does not decode) and NOT one where the
/// servers disagreed (the completeness cross-check carries the same start).
#[must_use]
pub fn is_exchange_failed(w: &CoreWarning) -> bool {
    use rl_core::spv::{ELECTRUM_CROSS_CHECK_DISAGREED, ELECTRUM_EXCHANGE_FAILED};
    matches!(w, CoreWarning::ElectrumDisagreement(d)
        if d.strip_prefix(ELECTRUM_EXCHANGE_FAILED)
            .and_then(|d| d.strip_prefix(": "))
            .is_some_and(|d| !d.starts_with(ELECTRUM_CROSS_CHECK_DISAGREED)))
}

/// P6-X151: the plain line of a Fast restore or import that goes on with the
/// P2P scan (`None` = another warning, or servers that disagreed: that one
/// stays an error).
#[must_use]
pub fn fallback_line(w: &CoreWarning) -> Option<&'static str> {
    if is_unreachable_fallback(w) {
        Some(scan_steps::FALLBACK_LINE)
    } else if is_slow_fallback(w) {
        Some(scan_steps::SLOW_LINE)
    } else if is_history_too_large(w) {
        Some(HISTORY_TOO_LARGE_LINE)
    } else if is_exchange_failed(w) {
        Some(EXCHANGE_FAILED_LINE)
    } else {
        None
    }
}

/// P6-X121: the toast's line for [`is_exchange_failed`]. A restore from words
/// raises it as well as an import, so it names neither.
pub const EXCHANGE_FAILED_LINE: &str = "The Electrum servers couldn't finish the request. \
     Using the peer-to-peer network instead (slower, more private).";

/// P6-X63b: the step rows as the screens' `ScanStep` model.
fn scan_step_model(rows: &[scan_steps::StepRow]) -> slint::ModelRc<crate::ScanStep> {
    let items: Vec<crate::ScanStep> = rows
        .iter()
        .map(|r| crate::ScanStep {
            name: crate::i18n::tr(r.kind.name()).as_ref().into(),
            state: r.state as i32,
        })
        .collect();
    slint::ModelRc::from(items.as_slice())
}

/// Flatten [`CoreHandle::call`]'s double result: outer = command-thread
/// transport (panic → `CoreError::Other`), inner = the Core API result.
fn flatten_result<T>(res: Result<Result<T, CoreError>, CoreError>) -> Result<T, CoreError> {
    match res {
        Ok(inner) => inner,
        Err(e) => Err(e),
    }
}

/// Which receive command pass to run (P5-FX-019a; P6-X74).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReceivePass {
    /// Screen entry: the lowest unused address (passive, no allocation).
    Current,
    /// "New address": ask where new addresses come from, then allocate —
    /// or land as a panel when the wallet holds imported keys.
    New,
    /// The warning's "I understand, make a new address": record the
    /// acknowledgement, then allocate.
    NewAcknowledged,
}

/// P6-V19a (finding 011 "The timer"): a sleep or hibernation between two
/// auto-lock ticks longer than this locks an unlocked wallet at once
/// ([`AppVm::slept_between_ticks`]).
pub const RESUME_LOCK_GAP: Duration = Duration::from_secs(60);

/// The fiat-price refresh cadence (P5-FX-012 item 2): while Home is shown
/// (and on entering Home or Send) the app VM looks the price up again only
/// when this much time passed since the previous lookup — Core caches its
/// price for 5 min, so a faster cadence would only re-read that cache.
/// P6-X39 (review C1, money): the Send form is NOT on the schedule — a
/// lookup that failed while it is shown would take a typed fiat amount
/// away under the user's hands.
pub const PRICE_REFRESH: Duration = Duration::from_secs(5 * 60);

/// P6-X76b: the shortest gap between two future-badge reads that a wallet
/// change (a block, a tx) asks for. A scan's stream of flushes would
/// otherwise read the ledger's futures back to back; a block every ~2 min is
/// far apart, and entering a screen asks at once.
pub const FUTURE_BADGE_GAP: Duration = Duration::from_secs(10);

/// The future-badge read's throttle decision (review P6-X76b r1 — the
/// node-less VM tests pin it; no read is issued by the decision, the caller
/// does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BadgeRead {
    /// Issue the read now (at most one in flight, at most once per
    /// [`FUTURE_BADGE_GAP`]).
    Issue,
    /// Keep the ask for the tick (the last read is inside the gap, or a
    /// read is already in flight).
    Defer,
    /// No read and no kept ask (no badge screen shown, or the tick found
    /// nothing due).
    No,
}

/// P6-X39: the wait after a lookup that found no price (offline, the server
/// unreachable or rate-limiting): the `≈ —` tip promises another try "in a
/// few minutes", and the line comes back by itself when one succeeds. Gentle
/// on a rate-limited server (one request per 2 min).
pub const PRICE_RETRY: Duration = Duration::from_secs(2 * 60);

/// P6-X134 (the owner, 11-30): Home keeps the last price this long while the
/// lookups after it fail (a rate-limiting server answers one in a few). Home's
/// line only: the Send form converts with the price of its own lookup or not
/// at all.
pub const PRICE_KEEP: Duration = Duration::from_secs(30 * 60);

impl AppVm {
    /// Build the app VM.
    ///
    /// `initial` is the route shown at startup (a walletless start lands on
    /// onboarding; a locked wallet lands on the lock screen — the bootstrap
    /// picks it from `Core::wallet_status`, P5-FX-001).
    /// `auto_lock` is the idle limit (zero disables auto-lock).
    #[must_use]
    pub fn new(
        app: Rc<App>,
        handle: Option<CoreHandle>,
        auto_lock: Duration,
        initial: Screen,
    ) -> Self {
        // P6-V44: the time settings are process-wide (every time text reads
        // them); a new app starts from the defaults until `gui.toml` seeds
        // them (so each UI test starts clean too).
        format::reset_time_settings();
        // P6-X37: the decimals too (2 until `gui.toml` seeds them).
        format::reset_rtm_decimals();
        let (results_tx, results_rx) = mpsc::channel();
        let tools_door = handle
            .clone()
            .map(|h| Arc::new(tools::CoreToolsDoor::new(h)) as Arc<dyn tools::ToolsDoor>);
        // P6-AS9a: the create-asset form's Core door (the tests swap a fake
        // one in through `set_asset_create_door` before wiring the screen).
        let mut asset_create_vm = asset_create::AssetCreateVm::default();
        if let Some(h) = &handle {
            asset_create_vm.set_door(Arc::new(asset_create::CoreAssetCreateDoor::new(h.clone())));
        }
        // P6-X88: the collateral list's door over the same handle.
        let collateral_vm = collateral::CollateralVm::new(handle.clone());
        Self {
            app,
            router: router::RouterVm::start(initial),
            toasts: ToastQueue::new(),
            sections: Sections::default(),
            lock: lock::LockVm::new(),
            onboarding_create: onboarding_create::OnboardingCreateVm::new(),
            onboarding_restore: onboarding_restore::OnboardingRestoreVm::new(),
            onboarding_import: onboarding_import::OnboardingImportVm::new(),
            onboarding_services: onboarding_services::OnboardingServicesVm::new(),
            base_config: None,
            words_check_last: None,
            words_check_throttled: false,
            home: home::HomeVm::new(),
            activity: activity::ActivityVm::new(),
            tx_detail: tx_detail::TxDetailVm::new(),
            row_menu: row_menu::RowMenuState::default(),
            row_menu_edit_label_pending: None,
            row_menu_explorer_pending: None,
            futures: futures::FuturesVm::new(),
            settings: settings::SettingsVm::new(),
            cert_pins: settings_network::CertPinVm::default(),
            security: settings_security::SettingsSecurityVm::new(),
            about: about::AboutVm::new(),
            // P6-X89: the About links' production launcher (the explorer
            // links' one; `set_about_opener` swaps a recorder in tests).
            about_opener: Box::new(tx_detail::spawn_browser),
            receive: receive::ReceiveVm::new(),
            address_book: address_book::AddressBookVm::new(),
            send_recipient: None,
            send_as_future: false,
            price_fetch_at: None,
            price_failed: false,
            price_kept: None,
            price_epoch: 0,
            price_source: price::core_price_source(),
            assets: assets::AssetsVm::new(),
            asset_review: None,
            asset_create: asset_create_vm,
            send_vm: None,
            preview_door: None,
            handle,
            test_clipboard: None,
            assets_in_flight: false,
            assets_stale: false,
            assets_refreshes: 0,
            sheet_cancels: 0,
            spend: spend_window::SpendWindowVm::default(),
            core_lock_requests: 0,
            auto_lock,
            last_activity: Instant::now(),
            last_activity_wall: SystemTime::now(),
            last_tick: Instant::now(),
            last_tick_wall: SystemTime::now(),
            results_tx,
            results_rx,
            synced_route: initial,
            auto_lock_pushed: None,
            net_pushed: (None, None),
            unlock_weak: false,
            sent_while_locked: None,
            left_while_sending: false,
            scan_state_seam: None,
            first_scan: false,
            first_scan_seam: None,
            asset_draft_out: false,
            refusal_while_locked: None,
            stale_words_results: 0,
            save_lost_to_lock: false,
            data_dir: None,
            weak_notice_shown: false,
            home_syncs: 0,
            badges_in_flight: false,
            badges_due: false,
            badges_last: None,
            send_syncs: 0,
            send_dirty: false,
            restore_months_for: None,
            restore_months_builds: 0,
            import_months_for: None,
            fallback_told: false,
            scan_context: None,
            services_retry: LoadRetry::default(),
            settings_retry: LoadRetry::default(),
            settings_loads: 0,
            tools: tools::ToolsVm::new(),
            tools_door,
            second_factor: second_factor::SecondFactorVm::default(),
            backup: backup::BackupVm::default(),
            restore_backup: backup::RestoreBackupVm::default(),
            collateral: collateral_vm,
            file_dialog: Box::new(file_dialog::NoDialog),
            export: export::ExportVm::default(),
            export_source: Box::new(export::CoreSource),
            export_zone: None,
        }
    }

    /// Sync every global once (call right after construction / wiring).
    pub fn start(&mut self) {
        self.sync_all();
        // P6-V48: the restore screen's file line ("No file chosen yet.");
        // every later change syncs it.
        self.sync_restore_backup();
        // P6-V19a: an app that opens on the lock screen asks Core whether
        // the code box shows (and whether a code wait is still running).
        if self.router.current() == Screen::Lock {
            self.request_lock_status();
        }
        // P6-V19c: an app that opens on the Security page asks Core for the
        // switch and the two-step hint, as entering the page does.
        if self.router.current() == Screen::SettingsSecurity {
            self.request_lock_status();
        }
    }

    /// Entering Home (P5-FX-012 items 1 + 2): seed its rows from the
    /// wallet's recent history and refresh the fiat price when due.
    /// Fired on every Home entry — back navigation, a successful unlock,
    /// onboarding/restore/asset-sheet completion — so Home never opens on
    /// a stale "No activity yet" when the ledger has rows.
    pub(crate) fn enter_home(&mut self) {
        self.issue_home_history();
        // P6-X76b: the recent rows' future badges.
        self.issue_future_badges();
        self.issue_price();
        // P6-V21: the nudge card or line may need Core's two-step state.
        self.two_step_on_home();
        // P6-X80: the old-backup question (a restore lands on the lock
        // screen; its unlock enters Home).
        self.issue_held_sends();
        // P6-X118: the notice of a long first scan.
        let ctx = self.scan_context();
        self.home.scan_notice_update(&ctx);
    }

    /// P6-X80: read the question about a restored OLD backup's unconfirmed
    /// sends (`Core::held_sends`); it lands as [`VmResult::HeldSends`].
    /// No-op without a handle (node-less UI tests).
    pub(crate) fn issue_held_sends(&mut self) {
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.held_sends()),
            move |res| {
                let _ = tx.send(VmResult::HeldSends(flatten_result(res).ok().flatten()));
            },
        );
    }

    /// P6-X80: the card's answer — `true` for "Send again", `false` for
    /// "Don't send" (`Core::answer_held_sends`; it lands as
    /// [`VmResult::HeldSendsAnswered`]). One answer at a time; the buttons
    /// wait while it is out.
    pub fn answer_held_sends(&mut self, send_again: bool) {
        self.note_activity();
        if self.home.held_answer().is_some() || self.home.held_sends().is_none() {
            return;
        }
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        self.home.set_held_answer(Some(send_again));
        h.call(
            move |core, rt| rt.block_on(core.answer_held_sends(send_again)),
            move |res| {
                let _ = tx.send(VmResult::HeldSendsAnswered(flatten_result(res)));
            },
        );
        self.sync_home();
    }

    /// Fire the Home seed `Core::history` call (P5-FX-012 item 1): the five
    /// most recent ledger rows. The result lands as
    /// [`VmResult::HomeHistory`] and is upserted into the Home VM; the
    /// `TxChanged` flushes keep the rows current afterwards (item 1).
    /// No-op without a handle (node-less UI tests).
    pub(crate) fn issue_home_history(&mut self) {
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                rt.block_on(core.history(HistoryQuery {
                    from: None,
                    to: None,
                    label: None,
                    asset_id: None,
                    direction: None,
                    futures_only: false,
                    // P6-X130: Home's recent rows are the wallet's ordinary
                    // activity, not its futures (the Futures page owns those).
                    futures_history: false,
                    kinds: Default::default(),
                    before: None,
                    limit: Some(5),
                }))
            },
            move |res| {
                // A transport failure (the command thread died) seeds
                // nothing — the rows stay as the flushes left them.
                let _ = tx.send(VmResult::HomeHistory(res.unwrap_or_default()));
            },
        );
    }

    /// Refresh the fiat price when due (P5-FX-012 item 2): fire one price
    /// lookup ([`price::PriceSource`]; production: the services price
    /// toggle, then `Core::fiat_price`, which routes through SOCKS5 when
    /// configured) when [`PRICE_REFRESH`] passed since the last lookup —
    /// [`PRICE_RETRY`] after a failed one (P6-X39) — or none ran yet. Toggle
    /// off makes no network call. The answer lands as
    /// [`VmResult::FiatPrice`]. No-op without a handle.
    pub(crate) fn issue_price(&mut self) {
        let wait = if self.price_failed {
            PRICE_RETRY
        } else {
            PRICE_REFRESH
        };
        if self.price_fetch_at.is_some_and(|t| t.elapsed() < wait) {
            return;
        }
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        self.price_fetch_at = Some(Instant::now());
        let epoch = self.price_epoch;
        let source = Arc::clone(&self.price_source);
        h.call(
            move |core, rt| source(core, rt),
            move |res| {
                // A transport failure (the command thread died): nothing
                // is known, not even whether lookups are on — no line
                // (review C4), and the lookup is tried again later.
                let reply = res.unwrap_or_else(|_| price::PriceReply::unknown());
                let _ = tx.send(VmResult::FiatPrice { epoch, reply });
            },
        );
    }

    /// P6-X39: look the price up again when it is due while Home is shown —
    /// from the 200 ms pump, so a line that failed comes back by itself
    /// without leaving the screen (before, a lookup ran only on entering
    /// Home or Send, and a failure hid the line until then).
    ///
    /// Home only (review C1, money): the Send form keeps its one lookup on
    /// entry ([`Self::enter_send`]). A scheduled lookup that fails while the
    /// user fills the form in Fiat mode would take the price, and the typed
    /// amount with it, from under them every few minutes.
    fn autoload_price(&mut self) {
        if self.router.current() == Screen::Home {
            self.issue_price();
        }
    }

    /// P6-X39: the wallet's price settings changed (a currency chip or a
    /// Services save landed). The next lookup goes out now — before, the
    /// 5-minute gate kept the old currency's figure, and the first lookup
    /// after it failed hid the line until another Home visit 5 minutes
    /// later. A lookup still on its way for the old settings is dropped when
    /// it lands. `placeholder`: the shown figure is in the old currency, so
    /// `≈ —` holds the line until the new one lands — and the Send form
    /// drops the old currency's price (review C2, money): it leaves Fiat
    /// mode and a typed fiat amount is cleared, so the old rate never
    /// converts a number meant in the new currency. Fiat comes back with
    /// the new price.
    fn restart_price_lookup(&mut self, placeholder: bool) {
        self.price_epoch = self.price_epoch.wrapping_add(1);
        self.price_fetch_at = None;
        self.price_failed = false;
        self.price_kept = None;
        if placeholder {
            self.home.set_fiat_pending();
            self.sync_home();
            if let Some(send_vm) = self.send_vm.clone() {
                send_vm
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .apply_price(None);
                self.sync_send_form();
            }
        }
        self.issue_price();
    }

    /// Swap the price lookup (P6-X39 seam): the GUI tests and the ui-shots
    /// install a fake source so nothing touches the network; production
    /// keeps [`price::core_price_source`].
    pub fn set_price_source(&mut self, source: price::PriceSource) {
        self.price_source = source;
    }

    /// Test hook (P6-X39): move the last price lookup `by` into the past, as
    /// if that much time had passed, so a test reaches the retry
    /// ([`PRICE_RETRY`]) without waiting minutes. The pump's own schedule
    /// then sends the lookup.
    #[doc(hidden)]
    pub fn backdate_price_lookup(&mut self, by: Duration) {
        self.price_fetch_at = self.price_fetch_at.and_then(|t| t.checked_sub(by));
    }

    /// Test hook (P6-X134): the kept price is `by` older.
    #[doc(hidden)]
    pub fn backdate_kept_price(&mut self, by: Duration) {
        self.price_kept = self
            .price_kept
            .take()
            .and_then(|(t, p)| Some((t.checked_sub(by)?, p)));
    }

    /// P6-X134: Home's price for an answer: its own, else the kept one while
    /// that is young enough.
    fn home_price(&mut self, reply: &price::PriceReply) -> Option<rl_core::api::FiatPrice> {
        if let Some(p) = &reply.price {
            self.price_kept = Some((Instant::now(), p.clone()));
        } else if !reply.lookups_on {
            self.price_kept = None;
        }
        self.price_kept
            .as_ref()
            .filter(|(at, _)| at.elapsed() < PRICE_KEEP)
            .map(|(_, p)| p.clone())
    }

    /// The router (forward navigation is a screen's own action).
    ///
    /// P5-FX-007 (Fable 007): user-initiated forward navigation IS input
    /// (every production caller is a button/selection), so it resets the
    /// idle clock — programmatic transitions bypass this and use the
    /// router directly.
    pub fn navigate(&mut self, s: Screen) {
        self.note_activity();
        // P6-V11 (Fable 015): leaving Receive saves a typed label.
        self.commit_receive_label_on_leave();
        // Leaving the security screen: the revealed words wipe (closed lane
        // — decision 1: "cleared when you leave"), in the VM AND in the
        // global's model (the one display surface).
        if self.router.current() == Screen::SettingsSecurity {
            self.security.clear_words();
            self.sync_security();
        }
        self.router.navigate(s);
        self.enter_screen(s);
    }

    /// A rail item (or the narrow-window menu panel) was picked
    /// (P5-FX-002a, Fable 002 D9 item 3): the stack resets to `[Home]`
    /// (Home picked) or `[Home, s]`, so Escape returns Home — a pick never
    /// leaves the deeper stack the user had climbed (see
    /// `RouterVm::reset_to_home_then`). The picked route's entry hooks run
    /// exactly as for a forward push (`enter_screen`).
    ///
    /// P5-FX-007 (Fable 007): a rail pick is a user click — it resets the
    /// idle clock (see [`Self::navigate`]).
    pub fn nav_to(&mut self, s: Screen) {
        self.note_activity();
        // P6-V11 (Fable 015): leaving Receive saves a typed label.
        self.commit_receive_label_on_leave();
        // Leaving the security screen by rail pick: same wipe as back
        // (closed lane — decision 1), before the stack changes.
        if self.router.current() == Screen::SettingsSecurity {
            self.security.clear_words();
            self.sync_security();
        }
        // The pick closes the menu panel (display state — .slint sets it
        // too, for immediate feedback before this tick syncs).
        self.app.global::<NavGlobal>().set_open(false);
        self.router.reset_to_home_then(s);
        self.enter_screen(s);
    }

    /// The per-route entry hooks (shared by [`Self::navigate`] and
    /// [`Self::nav_to`]) + the global sync: every route that needs a fetch
    /// or a fresh VM seeds itself here.
    ///
    /// P5-FX-007 (Fable 007): no `note_activity` here — a route entry is
    /// not an input. User-initiated transitions count through their own
    /// callbacks (`navigate`/`nav_to`); programmatic ones (pump results,
    /// the auto-lock push) go straight to the router and never reset the
    /// idle clock.
    fn enter_screen(&mut self, s: Screen) {
        if s == Screen::Activity {
            // Entering the activity screen: plan its first page(s) and the
            // futures/assets aux fetch (P5-B1-2 decisions 1–3).
            self.enter_activity();
        }
        if s == Screen::Home {
            // Entering Home (P5-FX-012 items 1–2): seed the rows from the
            // wallet's recent history and refresh the fiat price when
            // due — covers back navigation and every forward route to
            // Home.
            self.enter_home();
        }
        if s == Screen::Futures {
            // Entering the futures screen: fetch its locks (P5-B1-4).
            self.enter_futures();
        }
        if s == Screen::Settings {
            // Entering the settings screen: the services section re-reads
            // the wallet's values (a fresh shared VM — the currency chips'
            // RMW may have moved `fiat_currency` since the last visit;
            // P5-B3-1b).
            self.enter_settings();
        }
        if s == Screen::SettingsSecurity {
            // Entering the security screen (P5-B3-2): a FRESH VM — the
            // previous visit's words were wiped when the screen was left.
            self.enter_security();
        }
        if s == Screen::About {
            // Entering the About screen (P5-B3-2): the version and the
            // update state sync to the global (a failed check or a gated
            // URL leaves the lines empty until the next result).
            self.sync_about();
        }

        if s == Screen::Receive {
            // Entering the receive screen: ask Core for the current unused
            // address + its QR (P5-B2-1 decision 1).
            self.enter_receive();
        }
        if s == Screen::AddressBook {
            // Entering the address book: load the saved contacts (P5-B2-2
            // decision 2).
            self.enter_address_book();
        }
        if s == Screen::Assets {
            // Entering the assets screen: fetch the held balances plus each
            // asset's metadata source (P5-A4-1).
            self.enter_assets();
        }
        if s == Screen::AssetCreate {
            // P6-AS9a: the form loads the owner picker's rows (the picker
            // defaults to the first row when they land).
            self.enter_asset_create();
        }
        if s == Screen::Send {
            // Entering the send screen: a picked contact pre-fills the
            // address (used once); without a pick the draft stays as it
            // was — no reset-on-entry (P5-B2-F3).
            self.enter_send();
        }
        if s == Screen::Tools {
            // P6-V26: the card plans at once and loads its destination list.
            self.enter_tools();
            // P6-V26b: the backup section suggests a file and reads whether
            // two-step unlock is on (its code box).
            self.enter_backup();
            // P6-X88: the smartnode collateral list is read again.
            self.enter_collateral();
        }
        if s == Screen::SecondFactorSetup {
            // P6-V21: the setup page asks Core for a fresh setup.
            self.enter_second_factor_setup();
        }
        if s == Screen::LockReset {
            // P6-V21: the reset form reads Core's reset kind again.
            self.enter_lock_reset();
        }
        self.sync_all();
    }

    /// Escape (decision 1 + 2 + 3, in priority order):
    ///
    /// 1. a toast is on screen → dismiss it (sticky included — the user
    ///    dismisses errors by hand);
    /// 2. the lock screen is shown → do nothing (it has no back; only a
    ///    correct unlock exits it — no modal dead-end AND no bypass);
    /// 3. otherwise → pop the back stack (a no-op at the root).
    pub fn escape(&mut self) {
        self.note_activity();
        if self.toasts.current().is_some() {
            let _ = self.toasts.dismiss();
            self.sync_all();
            return;
        }
        if self.router.current() == Screen::Lock {
            return;
        }
        // P6-V14 (finding 020): with the words shown, the first Escape (or
        // Back — the same handler) only hides them; the next one goes back.
        if self.router.current() == Screen::SettingsSecurity && self.security.has_words() {
            self.security.clear_words();
            self.sync_security();
            return;
        }
        // P6-V11 (Fable 015): leaving Receive by back saves a typed label.
        self.commit_receive_label_on_leave();
        // Leaving the security screen by back: the revealed words wipe
        // (closed lane — decision 1), before the route changes.
        if self.router.current() == Screen::SettingsSecurity {
            self.security.clear_words();
            self.sync_security();
        }
        // The onboarding create screen owns its own back behaviour (P5-A2-1
        // decision 1): before the words are shown a back pops normally; after,
        // an ask-before-leaving shows first (Escape on the ask stays).
        if self.router.current() == Screen::OnboardingCreate {
            match self.onboarding_create.escape_request() {
                // P6-X136 item 2: Cancel (and Escape) leave step 1 — the typed
                // name, password and confirm are wiped with the route (the
                // fields are the slint screen's; the VM keeps no copy of them).
                onboarding_create::EscapeOutcome::GoBack => {
                    self.clear_create_form();
                }
                onboarding_create::EscapeOutcome::AskToLeave
                | onboarding_create::EscapeOutcome::Stay => {
                    self.sync_all();
                    return;
                }
            }
        }
        // P6-V26: the close warning, the Tools review sheet and the
        // destination list close first (each like its own Cancel).
        // P6-V46: the export sheet's picker view, then the sheet.
        // P6-X143: the activity's wheels' card, before the export's.
        if self.activity_escape() {
            return;
        }
        if self.export_escape() {
            return;
        }
        if self.tools_escape() {
            return;
        }
        // P6-X118: the scan notice (its own Escape is the notice's; this is
        // Back and a focus elsewhere).
        if self.router.current() == Screen::Home && self.home.scan_notice_shown() {
            self.close_scan_notice();
            return;
        }
        // P6-AS9a: the create-asset form's outside-address popup closes
        // first (like its own Cancel).
        if self.asset_create_escape() {
            return;
        }
        // P5-FX-010: Escape on the send sheet cancels it — the router
        // pops back to the form (which keeps its values behind the
        // sheet) and the sheet's transient state drops.
        if matches!(
            self.router.current(),
            Screen::SendReview | Screen::SendReviewFuture
        ) {
            self.send_sheet_cancelled();
            self.sync_all();
            return;
        }
        // P6-BADGE-2 item 2: the Activity status legend is an OVERLAY on the
        // screen (behind the header's info button), not a screen — the first
        // Escape closes it (the second press / Escape that hides it); only a
        // legend-closed Escape pops back as usual.
        if self.router.current() == Screen::Activity
            && self.app.global::<ActivityGlobal>().get_legend_open()
        {
            self.app.global::<ActivityGlobal>().set_legend_open(false);
            self.sync_all();
            return;
        }
        if self.router.can_go_back() {
            let _ = self.router.go_back();
            self.sync_all();
            // P6-X54 (a5 Gemini F3): back on the lock screen (from "Lost
            // your authenticator?" by Escape or Back), the password box
            // takes the focus again; app.slint's route join skips route 0,
            // so the focus stayed on the hidden reset form.
            if self.router.current() == Screen::Lock {
                self.app.invoke_focus_lock_field();
            }
        }
    }

    /// P6-X136: the create form is left: what was typed goes.
    fn clear_create_form(&mut self) {
        let g = self.app.global::<OnboardingGlobal>();
        g.set_name(SharedString::new());
        g.set_password(SharedString::new());
        g.set_confirm_password(SharedString::new());
        self.onboarding_create.cancel_identity();
    }

    /// P6-X136 item 2: the Cancel button beside Create abandons the wizard and
    /// returns to the Welcome screen — the wizard's only entry (it is reached
    /// only from Welcome). The typed name, password and confirm clear with it.
    /// A wizard started at the root (a cold start straight into Create, as the
    /// UI test does) has no stack to pop, so it lands on Welcome directly.
    pub fn cancel_create(&mut self) {
        self.note_activity();
        if self.router.current() != Screen::OnboardingCreate
            || self.onboarding_create.create_in_flight()
        {
            return;
        }
        self.clear_create_form();
        if self.router.can_go_back() {
            let _ = self.router.go_back();
        } else {
            self.router.reset_root(Screen::OnboardingWelcome);
        }
        self.sync_all();
    }

    /// Record user activity (resets the auto-lock idle clock).
    pub fn note_activity(&mut self) {
        self.last_activity = Instant::now();
        // P6-F006 item 5: the wall stamp too, so a suspend that elapses the
        // limit is detected on the next tick (see `last_activity_wall`).
        self.last_activity_wall = SystemTime::now();
        // Fable 022 item 4: a user action may mirror ANY screen section,
        // so it dirties all of them — the next `sync_all` refreshes every
        // global exactly as before. Result paths mark only what they
        // touched and never go through here.
        self.sections.dirty_all();
    }

    /// Queue a toast (decision 2: one visible at a time).
    ///
    /// P5-FX-007 (Fable 007): a toast is NOT user activity — `Core` warnings
    /// arrive without any input, so a recurring warning must not keep the
    /// wallet unlocked (the old code reset the idle clock here AND in
    /// `on_toast_dismissed`, twice per toast). See `AutoLock.activity`.
    pub fn push_toast(&mut self, t: Toast) {
        self.toasts.push(t);
        if self.toasts.current().is_none() {
            let _ = self.toasts.promote();
        }
        self.sections.toast.dirty = true;
        self.sync_toast();
    }

    /// Feed one pump flush: every `Warning` becomes a toast (in order), and
    /// the coalesced values feed the home screen (P5-B1-1 decision 3: the
    /// recent rows refresh on every `TxChanged`; the pill and balances on the
    /// latest `Sync` / `BalanceChanged`) AND the activity screen (P5-B1-2
    /// decision 3: one row upsert per `TxChanged`, never a whole-model
    /// rebuild; the global is written only while the screen is shown).
    pub fn handle_flush(&mut self, flush: &UiFlush) {
        for w in &flush.warnings {
            // P6-V26: a running consolidation's one-peer warnings fold
            // into one line on the Tools card (with a count), not a toast
            // per transaction.
            if self.tools_fold_warning(w) || is_cli_only_notice(w) {
                continue;
            }
            // P6-V31: a refused Electrum server — Settings → Network re-reads
            // the pin file so its line and trust action follow.
            if let CoreWarning::Message(m) = w
                && rl_core::electrum_pins::is_refusal_message(m)
            {
                self.cert_pins.refresh();
                self.sections.settings.dirty = true;
            }
            // P6-X63b: a Fast restore or import that reached no Electrum
            // server falls back to the P2P scan with one plain line on its
            // screen (no error toast, no question); a failure mid-exchange
            // keeps today's warning.
            // P6-X118: a screen that ended first has told it in a toast.
            // P6-X151: so does one the servers refused, were too slow for or
            // broke off: its line stays on the screen and goes on to Home's
            // scan notice (a toast of four seconds was gone before it was read).
            if let Some(line) = fallback_line(w) {
                if self.first_scan_on_screen() {
                    self.onboarding_restore.note_fallback(line);
                    self.onboarding_import.note_fallback(line);
                    self.sections.onboarding_restore.dirty = true;
                    self.sections.onboarding_import.dirty = true;
                    continue;
                }
                if std::mem::take(&mut self.fallback_told) {
                    continue;
                }
                self.home.scan_notice_reason(line);
                self.sections.home.dirty = true;
            }
            self.push_toast(warning_toast(w));
        }
        // The restore screen's progress line (PLAN §7.2 decision 2): a
        // `Sync` event drives "Restoring… <line>" from the real numbers
        // (P5-FX-020c) while a restore runs. The import screen shows the
        // same line-set (P6-X60); each VM ignores the sync outside its
        // own in-flight step. P6-X118: when a created wallet's block scan
        // begins, its screen routes on (restore → services, import →
        // services); the Home paused-scan banner clears when the resumed
        // scan reaches its target.
        if let Some(sync) = &flush.sync {
            // Fable 022 item 4: a `Sync` line may drive the restore/import
            // progress lines (and the Home pause banner) — mark them. P6-V41b
            // (finding 069 item 1): only while that flow is in flight — at
            // any other step each VM ignores the sync, so a wallet's sync
            // stream no longer rewrites both onboarding globals per batch.
            if self.onboarding_restore.step() == onboarding_restore::Step::Restoring {
                self.sections.onboarding_restore.dirty = true;
            }
            if self.onboarding_import.step() == onboarding_import::Step::Importing {
                self.sections.onboarding_import.dirty = true;
            }
            let ctx = self.scan_context();
            let mut ended = false;
            if self.onboarding_restore.sync_progress_in(sync, &ctx) {
                self.finish_restore();
                self.tell_fallback(self.onboarding_restore.fallback_line());
                ended = true;
            }
            if self.onboarding_import.sync_progress_in(sync, &ctx) {
                self.finish_import();
                self.tell_fallback(self.onboarding_import.fallback_line());
                ended = true;
            }
            if ended {
                // P6-X118: the next screen is on now, not with the next result.
                self.sync_all();
            }
            // P6-X60: the shown screen's lines are written here. The tick
            // runs `sync_all` only when a Core result lands, and none does
            // during a first scan — so the line stayed at "Importing…
            // starting" while the scan ran. A hidden screen stays marked
            // (P6-V41b).
            if self.sections.onboarding_restore.dirty && self.route() == Screen::OnboardingRestore {
                self.sync_onboarding_restore();
            }
            if self.sections.onboarding_import.dirty && self.route() == Screen::OnboardingImport {
                self.sync_onboarding_import();
            }
            // P6-X69f (X69c review C2): a paused scan ends steady too; the
            // slot says whether the scan is still owed. The banner stays then.
            self.home.set_scan_state(rl_core::spv::spv_scan_state());
            let owed = matches!(
                self.home.scan_state(),
                Some(rl_core::spv::ScanState::Initial | rl_core::spv::ScanState::Recheck)
            );
            if self.home.paused_scan() && !owed && onboarding_restore::scan_settled(sync) {
                self.home.set_paused_scan(false);
                self.sections.home.dirty = true;
            }
        }
        if !flush.is_empty() {
            // Fable 022 item 4: a non-empty flush feeds every one of these
            // sub-VMs — mark exactly those sections. P6-V41b (finding 069
            // item 1): only the SHOWN screen's global is written here; a
            // hidden one stays marked and is written by the `sync_all` pass
            // that enters it (the pass that shows the screen).
            self.sections.home.dirty = true;
            self.sections.activity.dirty = true;
            self.sections.tx_detail.dirty = true;
            self.sections.futures.dirty = true;
            self.sections.settings.dirty = true;
            self.home.apply_flush(flush);
            // P6-X110: on every screen, so a round begun on another one is
            // measured from its start.
            let ctx = self.scan_context();
            self.home.bar_update(&ctx);
            if self.route() == Screen::Home {
                self.home.scan_notice_update(&ctx);
            }
            self.sync_home();
            // Every balance flush feeds the Send form's spendable amount
            // (P5-FX-012 item 3): Core's confirmed spendable — the number
            // Home shows as Available — so the form's over-balance check
            // and its fiat line run on real data. The VM takes the amount at
            // once; the form's global only while a Send route is shown.
            if let (Some(bal), Some(send_vm)) = (flush.balances, self.send_vm.clone()) {
                send_vm
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .set_spendable(bal.confirmed_sats);
                self.sync_send_form();
            }
            self.activity.apply_flush(flush);
            if self.route() == Screen::Activity {
                self.sync_activity();
            }
            // The tx detail (P5-B1-3): the tip drives the "n of 6" line and a
            // `TxChanged` for the shown txid refreshes its badge.
            if let Some(t) = flush.tip {
                self.tx_detail.set_tip(t.height);
                // The futures countdowns count blocks from the confirming
                // block: the latest tip is their height reference (P5-B1-4).
                self.futures.set_tip(t.height);
            }
            for tx in &flush.txs {
                self.tx_detail.apply_tx(tx);
            }
            if self.route() == Screen::TxDetail {
                self.sync_tx_detail();
            }
            if self.route() == Screen::Futures {
                self.sync_futures();
            }
            // The settings screens (P5-B3-1): the peers line refreshes on
            // every `PeersChanged`, and a `Sync`-carrying flush — an event
            // (Fable 043) or the restart hook's snapshot flush (Fable 003) —
            // clears "Reconnecting…" after a restart (decision 1).
            self.settings.apply_flush(flush);
            if self.route() == Screen::Settings {
                self.sync_settings();
            }
            if self.route() == Screen::SettingsNetwork {
                self.sync_network();
            }
            // P6-V26: the coins changed — a shown Tools card plans again
            // (never while its review sheet is open or a run is on).
            if !flush.txs.is_empty() || flush.balances.is_some() {
                self.tools_balances_changed();
            }
            // P6-FSHOTS-F1a: a wallet change (a tx or a balance) can add or
            // move an asset. The Assets screens fetched on entry only, so a
            // row booked while one was open never showed until the user
            // left and came back: refetch while one of them is shown.
            if (!flush.txs.is_empty() || flush.balances.is_some())
                && matches!(self.route(), Screen::Assets | Screen::AssetDetail)
            {
                self.issue_assets();
            }
            // P6-AS10: the sync line moved — Mint may come on or go off.
            if flush.sync.is_some() && self.route() == Screen::AssetDetail {
                self.sync_asset_detail();
            }
            // P6-X76b: a block can unlock a future and a tx can be a new
            // one: while a badge screen shows, read the locks again
            // (throttled — [`wallet_moved_for_badges`]).
            if flush.tip.is_some() || !flush.txs.is_empty() {
                self.wallet_moved_for_badges();
            }
        }
    }

    /// The on-screen toast dismissed itself (the KitToast timer ran out), or
    /// the user clicked it away (P6-X54: any toast, sticky ones included).
    ///
    /// P5-FX-007 (Fable 007): the auto-dismissal is not user activity — the
    /// old `note_activity` here reset the idle clock on every toast that
    /// expired, so a stream of warnings could never let the wallet lock.
    pub fn on_toast_dismissed(&mut self) {
        let _ = self.toasts.dismiss();
        let _ = self.toasts.promote();
        self.sync_toast();
    }

    /// Show the lock screen (auto-lock fired, or a manual lock).
    ///
    /// Pushes `Lock` onto the stack (so a successful unlock pops back to
    /// exactly where you were), clears the outcome state and focuses the
    /// password field.
    ///
    /// P5-FX-007 (Fable 007): no `note_activity` here — the auto-lock firing
    /// is the consequence of idle, not an input, and a manual lock ends the
    /// unlocked session anyway (the clock restarts on unlock).
    pub fn show_lock(&mut self) {
        // P6-V19b: every lock (manual, timer, Core-pushed) cancels an open
        // send sheet first — the draft drops, the boxes empty.
        self.spend_on_lock();
        // P6-X132: the row menu goes with the lock — closed BEFORE the lock
        // screen covers the app, so once the wallet locks no item can run.
        self.close_row_menu();
        // The lock screen replaces the whole app: the revealed words wipe
        // (closed lane — decision 1), even though the route change here
        // bypasses `navigate`.
        // P6-X04 (finding 121): on EVERY route — a Show-words result can
        // land after the user left Security, so the words are wiped
        // wherever the lock finds the app, and a request still running is
        // dropped (its result is thrown away when it lands).
        if self.security.words_in_flight() {
            self.stale_words_results = self.stale_words_results.saturating_add(1);
        }
        self.security.cancel_show_words();
        self.sync_security();
        // P6-V21: the two-step setup page and the reset form come off the
        // stack (the unlock returns to the page under them).
        self.leave_second_factor_routes();
        // P5-FX-014 (Fable 014): every secret-bearing global wipes through
        // one listed function — the words models, the restore fields, the
        // WIF, the review-sheet password — before the lock covers the app.
        self.clear_secret_globals();
        // P6-V26: the lock closes the Tools review sheet (its plan may be
        // gone); a running consolidation's progress view stays.
        self.tools_on_lock();
        // P6-AS9b: a create's Review press ends (Core drops its drafts on
        // lock) and its popup closes; the fields stay.
        self.asset_create_on_lock();
        // P6-X13 item 2: a Save dialog still open loses its answer (just
        // below); the next unlock tells the user. Auto-lock never waits for
        // a dialog: a user who walks away keeps a locked wallet.
        if self.backup.save_dialog_open() || self.export.save_dialog_open() {
            self.save_lost_to_lock = true;
        }
        // P6-V26b: the backup section's lines clear (its success line names
        // the file); its boxes cleared just above. P6-V48: an open Save
        // dialog's answer is dropped when it comes.
        self.backup_on_leave();
        // P6-V46: the export sheet closes; an open Save dialog's answer is
        // dropped when it comes.
        self.export_on_leave();
        // P6-V06-F1: the lock drops the Send form's "Send again at Priority"
        // offer (Core forgets its drafts and the refused send on lock).
        if let Some(send_vm) = &self.send_vm {
            send_vm.lock().unwrap_or_else(|p| p.into_inner()).on_lock();
        }
        // P6-X130: the lock empties the Futures page's rows — the two lock
        // lists AND the futures history (the same as the other pages); the
        // global writes now, before the route moves (a hidden wallet screen
        // would keep its last frame until the next visit otherwise).
        self.futures.on_lock();
        self.sync_futures();
        // P6-X144: the lock empties the Assets page's "Recent activity" too
        // (the same rule: when locked, nothing is shown on screen).
        self.assets.on_lock();
        self.sync_assets();
        if self.router.current() != Screen::Lock {
            self.router.navigate(Screen::Lock);
        }
        self.lock.begin_lock_screen();
        self.sync_all();
        self.app.invoke_focus_lock_field();
        // P6-V19a: Core says whether the code box shows (its hint while
        // locked) and whether a code wait is still running.
        self.request_lock_status();
    }

    /// P6-V19a: read `Core::lock_status` through the handle (it takes the
    /// runtime slot, so never on the UI thread); the result lands as
    /// [`VmResult::LockStatus`]. No-op without a handle.
    fn request_lock_status(&mut self) {
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        h.call(
            |core, _rt| core.lock_status(),
            move |res| {
                if let Ok(st) = res {
                    let _ = tx.send(VmResult::LockStatus(st));
                }
            },
        );
    }

    /// P6-V19a: "Lost your authenticator?" on the lock screen. P6-V21: it
    /// opens the reset form `lock_status().reset_kind` picks
    /// (`ui/screens/lock-reset.slint`).
    pub fn lost_authenticator(&mut self) {
        self.note_activity();
        self.open_lock_reset();
    }

    /// P5-FX-014 (Fable 014): every secret-bearing Slint global, wiped in
    /// ONE listed place; [`Self::show_lock`] calls it before the lock
    /// screen replaces the app:
    ///
    /// 1. the onboarding-CREATE words model (a user idle on the "write
    ///    these down" step);
    /// 2. the RESTORE words + passphrase fields;
    /// 3. the IMPORT WIF field — and its reveal toggle, back to masked;
    /// 4. the `SendReview` password;
    /// 5. the lock screen's own password box (P6-V01, Fable 009: the old
    ///    password must not wait in the box the lock screen shows) — and
    ///    its code box (P6-V19a, 008/009);
    /// 6. the Tools review sheet's password (P6-V26);
    /// 7. the Security page's boxes (P6-V19c, 008/009): the switch prompt's
    ///    password and code (the prompt closes), Show words' password and
    ///    code, Change password's three passwords and its code. The unlock
    ///    pops back to the page, so nothing typed before the lock waits
    ///    there — and the two-step Turn off prompt's password and code
    ///    (P6-V21);
    /// 8. the two-step setup page (P6-V21): Core drops the pending setup,
    ///    and the QR image, the setup key, the reset code, its switch, the
    ///    code and the password empty; the capture exclusion ends;
    /// 9. the lock-reset form (P6-V21): the recovery words, the passphrase,
    ///    the reset code and the password;
    /// 10. the Tools backup section's password and code boxes (P6-V26b);
    /// 11. the restore-from-backup screen's password box (P6-V26b);
    /// 12. the Tools review sheet's code box (P6-V47: the consolidation
    ///     sheet takes the two-step code the way the Send sheet does).
    ///
    /// The VM mirrors wipe with their fields (zeroized), so nothing behind
    /// the lock screen can ride on hidden word material. P6-V01 (Fable
    /// 001/009): the kit boxes bind their `TextInput` two-way, so clearing
    /// a global empties the box itself, and Slint 1.18.1 drops a
    /// `TextInput`'s undo/redo history when its text is assigned from
    /// outside (no Ctrl+Z brings a cleared password back). Slint's strings
    /// are freed, not zeroized (docs/THREAT-MODEL.md). NOT wiped here: the
    /// typed onboarding password fields (form input the retry keeps — they
    /// clear when their screen is left, [`Self::wipe_left_route_secrets`]).
    fn clear_secret_globals(&mut self) {
        self.sections.onboarding_create.dirty = true;
        self.sections.onboarding_restore.dirty = true;
        self.sections.onboarding_import.dirty = true;
        // 1 — the create words: zeroize the storage (the model rebuilds to
        // empty on the next sync — the dirty flag) and drop the model now.
        self.onboarding_create.clear_words();
        self.app
            .global::<OnboardingGlobal>()
            .set_words(slint::ModelRc::default());
        // 2 — the restore words + passphrase.
        self.onboarding_restore.wipe_words();
        let or = self.app.global::<OnboardingRestoreGlobal>();
        or.set_words(SharedString::new());
        or.set_passphrase(SharedString::new());
        // 3 — the import WIF (masked again).
        let oi = self.app.global::<OnboardingImportGlobal>();
        oi.set_wif(SharedString::new());
        oi.set_wif_revealed(false);
        // P7-W3 — the import wallet file's own password (masked again).
        oi.set_dat_password(SharedString::new());
        self.onboarding_import.reset_dat_password();
        // 4 — the review-sheet password and (P6-V19b) code boxes.
        let sr = self.app.global::<SendReview>();
        sr.set_password(SharedString::new());
        sr.set_code(SharedString::new());
        // 5 — the lock screen's boxes (P6-V01; the code box P6-V19a).
        let lg = self.app.global::<LockGlobal>();
        lg.set_password(SharedString::new());
        lg.set_code(SharedString::new());
        // 6 — the Tools review sheet's password (P6-V26).
        self.app
            .global::<ToolsGlobal>()
            .set_password(SharedString::new());
        // 7 — the Security page's boxes; the switch prompt closes
        // (P6-V19c, 008/009).
        self.security.on_lock();
        self.clear_security_boxes();
        // The Security global is not in `sync_all`: write the closed prompt
        // now, so the page the unlock pops back to shows it closed.
        self.sync_security();
        // 8 — the two-step setup page (P6-V21).
        self.close_second_factor_setup();
        // 9 — the lock-reset form (P6-V21).
        self.clear_lock_reset();
        // 10 — the Tools backup section's password and code (P6-V26b).
        let tb = self.app.global::<crate::ToolsBackup>();
        tb.set_password(SharedString::new());
        tb.set_code(SharedString::new());
        // 11 — the restore-from-backup screen's password (P6-V26b).
        self.app
            .global::<crate::OnboardingRestoreBackup>()
            .set_password(SharedString::new());
        // 12 — the Tools review sheet's code box (P6-V47).
        self.app
            .global::<ToolsGlobal>()
            .set_code(SharedString::new());
    }

    /// P6-V19c (008/009): every password and code box of the Security page,
    /// emptied (the two-way kit binding empties the boxes themselves).
    fn clear_security_boxes(&mut self) {
        self.security.new_password_edited("");
        let clear = SharedString::new;
        let g = self.app.global::<SecurityGlobal>();
        g.set_old_password(clear());
        g.set_new_password(clear());
        g.set_confirm_password(clear());
        g.set_change_code(clear());
        g.set_words_password(clear());
        g.set_words_code(clear());
        g.set_ask_password(clear());
        g.set_ask_code(clear());
        // P6-V21: the two-step Turn off prompt.
        g.set_off_password(clear());
        g.set_off_code(clear());
    }

    /// P6-V01 (Fable 009): a password box never outlives its screen. Every
    /// route change (a Back, a rail pick, a Cancel, the lock covering the
    /// app) clears the password globals of the screen that was left — with
    /// the two-way kit binding that empties the boxes too. The calls read
    /// their passwords at the press, so nothing still needs them.
    fn wipe_left_route_secrets(&mut self, left: Screen, now: Screen) {
        let clear = SharedString::new;
        match left {
            Screen::Lock => {
                // P6-V19a (008/009): the code box too.
                let g = self.app.global::<LockGlobal>();
                g.set_password(clear());
                g.set_code(clear());
            }
            // The plain and future sheets share one password box state;
            // moving between them is still the same review.
            Screen::SendReview | Screen::SendReviewFuture
                if !matches!(now, Screen::SendReview | Screen::SendReviewFuture) =>
            {
                let g = self.app.global::<SendReview>();
                g.set_password(clear());
                g.set_code(clear()); // P6-V19b (008/009)
            }
            // P6-V26: the Tools review sheet's password box (P6-V47: and its
            // code box).
            Screen::Tools => {
                let tg = self.app.global::<ToolsGlobal>();
                tg.set_password(clear());
                tg.set_code(clear());
                // P6-V26b: the backup section's password and code boxes.
                self.backup_on_leave();
                // P6-V46: the export sheet closes (its dialog answer drops).
                self.export_on_leave();
            }
            // P6-V21: the setup page (Core drops the pending setup; the QR,
            // the key, the reset code and both boxes empty; the capture
            // exclusion ends) and the reset form's boxes.
            Screen::SecondFactorSetup => self.close_second_factor_setup(),
            Screen::LockReset => self.clear_lock_reset(),
            // P6-V26b: the restore-from-backup screen's password box.
            Screen::OnboardingRestoreBackup => self.restore_backup_on_leave(),
            Screen::SettingsSecurity => {
                // P6-V19c: the code boxes and the switch prompt's boxes too;
                // the prompt closes.
                self.security.on_lock();
                self.clear_security_boxes();
                // P6-X54 (a5 Gemini F1): the revealed words too, whatever
                // moved the route (a send's reset to Home included), so the
                // VM copy and the Slint model never outlive the page.
                self.security.clear_words();
                self.sync_security();
            }
            Screen::OnboardingCreate => {
                self.onboarding_create.clear_checklist();
                let g = self.app.global::<OnboardingGlobal>();
                g.set_password(clear());
                g.set_confirm_password(clear());
            }
            Screen::OnboardingRestore => {
                self.onboarding_restore.clear_checklist();
                let g = self.app.global::<OnboardingRestoreGlobal>();
                g.set_password(clear());
                g.set_confirm_password(clear());
                // P6-X04 (finding 123 item 4, the owner, 11-24: "Wipe typed
                // words on onboarding Back"): the typed recovery words and
                // the passphrase go with the screen too.
                self.onboarding_restore.wipe_words();
                g.set_words(clear());
                g.set_passphrase(clear());
                self.sections.onboarding_restore.dirty = true;
            }
            Screen::OnboardingImport => {
                self.onboarding_import.clear_checklist();
                // P6-X145: an Open dialog left open loses its answer when it
                // comes (the backup form's rule).
                self.onboarding_import.dialog_left_open();
                let g = self.app.global::<OnboardingImportGlobal>();
                g.set_password(clear());
                g.set_confirm_password(clear());
                // P6-X04 (finding 123 item 4): the pasted private key goes
                // with the screen too, masked again.
                g.set_wif(clear());
                g.set_wif_revealed(false);
                // P7-W3: the wallet file's own password goes with the
                // screen too, masked again.
                g.set_dat_password(clear());
                self.sections.onboarding_import.dirty = true;
            }
            _ => {}
        }
    }

    /// A source row on the import chooser (P6-X165; before, one of
    /// Welcome's import buttons, P6-X139, and P7-W3's third, the Core
    /// wallet file): the other type than last time starts its own form
    /// (P6-R14 F1): the first one's path, xpub and mode go; the name
    /// stays.
    fn import_selected(&mut self, source: i32) {
        let before = self.onboarding_import.source_sel();
        self.onboarding_import_mut().source_selected(source);
        if self.onboarding_import.source_sel() != before {
            self.onboarding_import_mut().mode_selected(1);
            let g = self.app.global::<OnboardingImportGlobal>();
            g.set_dump_path(SharedString::new());
            g.set_xpub(SharedString::new());
            // P7-W3: the wallet file's password wipes on a source change
            // (masked again — the field is off with its row).
            g.set_dat_password(SharedString::new());
            self.onboarding_import.reset_dat_password();
        }
        self.navigate(Screen::OnboardingImport);
    }

    /// The import chooser's Back button (or Escape, through the router):
    /// back to Welcome (P6-X165). A chooser opened at the root — a cold
    /// start — lands on Welcome, as the restore form's Cancel (P6-X164)
    /// does.
    fn cancel_import_choose(&mut self) {
        if self.router.current() == Screen::OnboardingImportChoose {
            if self.router.can_go_back() {
                let _ = self.router.go_back();
            } else {
                self.router.reset_root(Screen::OnboardingWelcome);
            }
        }
        self.sync_all();
    }

    /// The Unlock button fired (pointer click, Space or Return): run
    /// `Core::unlock` with the field's password. The result lands in
    /// [`AppVm::pump_results`].
    pub fn request_unlock(&mut self) {
        self.note_activity();
        // P6-V19a: during a wait (Core's code wait, or the delay after five
        // wrong passwords) the button is disabled — Return in a box lands
        // here too, so the VM refuses it as well.
        if self.lock.unlock_in_flight() || self.lock.waiting() {
            return; // the button is disabled anyway — belt and braces
        }
        // P5-FX-014 (Fable 014): the field read lands straight in a
        // `SecretString` (zeroized on drop — at the end of the command
        // thread) instead of a plain `String`. P6-V19a: the code box too,
        // when it shows (a hidden box sends no code; Core then answers
        // `SecondFactorRequired` on a two-step wallet).
        let g = self.app.global::<LockGlobal>();
        let password: SecretString = Zeroizing::new(g.get_password().to_string());
        // P6-V20: judge the typed password against today's rule now (the
        // field clears when the result lands); only a bool is kept.
        self.unlock_weak = password_checklist::fails_rule_at_unlock(&password);
        let code: Option<SecretString> = self
            .lock
            .code_shown()
            .then(|| Zeroizing::new(g.get_code().to_string()));
        self.lock.begin_unlock();
        self.sync_all();
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.unlock_with_code(password, code)),
                    move |res| {
                        // `call` wraps the Core API result in a transport
                        // result; flatten (outer error wins nothing new).
                        // The status a success hands back is not needed
                        // here (V19b's sheet reads its own).
                        let _ = tx.send(VmResult::Unlock(flatten_result(res).map(|_| ())));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::Unlock(Err(CoreError::NotStarted)));
            }
        }
    }

    /// P6-V20 (finding 064 item 7): after a successful unlock, a password
    /// that fails today's rule is warned about, never forced — a notice once
    /// per run of the app, and a line on the Security page while unlocked.
    fn note_unlock_password_strength(&mut self, weak: bool) {
        self.security.set_weak_password(weak);
        if weak && !self.weak_notice_shown {
            self.weak_notice_shown = true;
            self.push_toast(Toast {
                kind: ToastKind::Warning,
                message: crate::i18n::tr(password_checklist::WEAK_UNLOCK_NOTICE).into_owned(),
                sticky: true,
            });
        }
        self.sync_security();
    }

    /// The "Create wallet" button fired: validate the name + password pair,
    /// run `Core::create_wallet` (decision 2: the typed password is the VM's
    /// `SecretString` for the flight) and land the result in
    /// [`AppVm::pump_results`].
    pub fn request_create(&mut self) {
        self.note_activity();
        let o = self.app.global::<OnboardingGlobal>();
        let name = o.get_name().to_string();
        // P5-FX-014 (Fable 014): the field reads land straight in
        // `SecretString`s (zeroized on drop); the `confirm` copy wipes
        // after the comparison, on every exit.
        let password: SecretString = Zeroizing::new(o.get_password().to_string());
        let mut confirm: SecretString = Zeroizing::new(o.get_confirm_password().to_string());
        if !self
            .onboarding_create
            .begin_create(&name, &password, &confirm)
        {
            // Invalid input (empty / weak / mismatched): the VM carries the
            // field errors; the typed values stay so the user can fix them.
            confirm.zeroize();
            self.sync_all();
            return;
        }
        // The call is in flight: the typed password clears from the fields
        // (decision 2 — the VM's SecretString holds it for the flight).
        o.set_password(SharedString::new());
        o.set_confirm_password(SharedString::new());
        self.sync_all();
        confirm.zeroize(); // the comparison is done — the copy never rides
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| {
                        rt.block_on(core.create_wallet(rl_core::api::CreateWallet {
                            name,
                            password,
                            passphrase: None,
                        }))
                    },
                    move |res| {
                        let _ = tx.send(VmResult::Create(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::Create(Err(CoreError::NotStarted)));
            }
        }
    }

    /// The startup config handed over by main: the base for a Fast restore
    /// restart (P5-A2-2 decision 2 — Electrum on, gui.toml servers).
    pub fn set_base_config(&mut self, cfg: CoreConfig) {
        self.base_config = Some(cfg);
    }

    /// The Fast-restart config: the startup config with the Electrum fast
    /// path on ("Fast" is the verified-Electrum fast restore, PLAN §7.2;
    /// the server list rides along with the base, from gui.toml).
    ///
    /// P6-X63b (item 3): Fast works with Settings → "Enable Electrum" off.
    /// The choice is FOR THIS RESTORE OR IMPORT ONLY: the setting is not
    /// turned on and gui.toml is not written (the next launch starts with
    /// Electrum off, as the user set it), and an empty server list (the
    /// setting off with no list) takes the curated servers, as an enabled
    /// setting with an empty list does (P6-V15).
    #[must_use]
    pub fn fast_restore_config(base: &CoreConfig) -> CoreConfig {
        let mut cfg = base.clone();
        cfg.electrum_enabled = true;
        if cfg.electrum_servers.is_empty() {
            cfg.electrum_servers = crate::config::curated_electrum_servers();
        }
        cfg
    }

    /// P6-X63b: the Private / Fast toggle on the import screen.
    pub fn import_mode_selected(&mut self, m: i32) {
        self.note_activity();
        self.onboarding_import.mode_selected(m);
        self.sync_all();
    }

    /// The words field was edited (wire): the VM mirrors the text
    /// (closed lane: `SecretString`) and, once the phrase holds exactly the
    /// selected count, a `Core::check_words` is fired — the only word
    /// oracle (PLAN §7.2 decision 1).
    pub fn words_edited(&mut self, text: &str) {
        self.note_activity();
        self.onboarding_restore.words_edited(text);
        self.fire_check();
    }

    /// The 12/24 toggle fired: re-evaluate the counter, then a check when
    /// the phrase is complete at the new count.
    pub fn word_count_selected(&mut self, n: i32) {
        self.note_activity();
        self.onboarding_restore.word_count_selected(n);
        self.fire_check();
    }

    /// A birthday month was picked (0 = "I don't know").
    pub fn birthday_selected(&mut self, sel: i32) {
        self.note_activity();
        self.onboarding_restore.birthday_selected(sel);
        self.sync_all();
    }

    /// P7-S3: a month in the import form's picker was picked (0 = "I don't
    /// know"); the pick is kept across a WIF ↔ xpub switch and ignored for
    /// a dump (its file brings its own dates).
    pub fn import_birthday_selected(&mut self, sel: i32) {
        self.note_activity();
        self.onboarding_import_mut().birthday_selected(sel);
        self.sync_all();
    }

    /// The Private/Fast toggle fired (0 = Private, 1 = Fast).
    pub fn mode_selected(&mut self, m: i32) {
        self.note_activity();
        self.onboarding_restore.mode_selected(m);
        self.sync_all();
    }

    /// Fire a `Core::check_words` when the VM says the phrase is ready; the
    /// result lands in [`AppVm::pump_results`] tagged with its generation.
    fn fire_check(&mut self) {
        // P5-FX-014 (Fable 014): debounce — at most one `check_words` per
        // 150 ms. A keystroke inside the window skips its check; the
        // trailing retry in [`Self::pump_results`] fires it once the
        // window opens, so the final phrase is always validated.
        let throttled_now = self
            .words_check_last
            .is_some_and(|last| last.elapsed() < Duration::from_millis(150));
        if throttled_now {
            self.words_check_throttled = true;
            self.sync_all();
            return;
        }
        let Some(check_gen) = self.onboarding_restore.begin_check() else {
            self.sync_all();
            return;
        };
        self.sections.onboarding_restore.dirty = true;
        let words = self.onboarding_restore.words_snapshot();
        self.words_check_last = Some(Instant::now());
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.check_words(&words)),
                    move |res| {
                        let _ = tx.send(VmResult::CheckWords(check_gen, res));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::CheckWords(check_gen, Err(CoreError::NotStarted)));
            }
        }
        self.sync_all();
    }

    /// The "Restore wallet" button fired (or Return on the form): validate
    /// the form through the VM, then — Private keeps the running Core and
    /// restores in place; Fast restarts the Core (Electrum on + the
    /// gui.toml servers, decision 2) and creates the wallet on the new
    /// Core BEFORE its startup runs (P6-X63b: `CoreHandle::restart_then`),
    /// so the startup's Scan phase takes the verified-Electrum fast path.
    pub fn request_restore(&mut self) {
        self.note_activity();
        let o = self.app.global::<OnboardingRestoreGlobal>();
        let name = o.get_name().to_string();
        // P5-FX-014 (Fable 014): the field reads land straight in
        // `SecretString`s; the confirm + passphrase copies wipe after the
        // validation (`begin_restore` captured the secrets in the VM).
        let password: SecretString = Zeroizing::new(o.get_password().to_string());
        let mut confirm: SecretString = Zeroizing::new(o.get_confirm_password().to_string());
        let mut passphrase: SecretString = Zeroizing::new(o.get_passphrase().to_string());
        let Some(req) =
            self.onboarding_restore
                .begin_restore(&name, &password, &confirm, &passphrase)
        else {
            // Invalid input: the field errors show; the typed values stay
            // so the user can fix them.
            confirm.zeroize();
            passphrase.zeroize();
            self.sync_all();
            return;
        };
        // In flight: the password fields clear (the VM's SecretStrings hold
        // them for the flight — P5-A2-1 decision 2). The words and
        // passphrase stay on the (now hidden) form and clear on the
        // result or the cancel.
        o.set_password(SharedString::new());
        o.set_confirm_password(SharedString::new());
        let fast = req.fast;
        self.sync_all();
        confirm.zeroize();
        passphrase.zeroize();
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                if fast {
                    let Some(base) = self.base_config.clone() else {
                        // No startup config (only possible outside main):
                        // degrade to a Private restore of the running Core.
                        tracing::warn!("restore: no base config — using Private");
                        self.onboarding_restore.scan_as_private();
                        let wallet = req.into_wallet();
                        h.call(
                            move |core, rt| rt.block_on(core.restore_wallet(wallet)),
                            move |res| {
                                let _ = tx.send(VmResult::Restore(flatten_result(res)));
                            },
                        );
                        return;
                    };
                    let cfg = Self::fast_restore_config(&base);
                    let wallet = req.into_wallet();
                    h.restart_then(
                        cfg,
                        move |core, rt| rt.block_on(core.restore_wallet(wallet)),
                        move |res| {
                            let _ = tx.send(VmResult::Restore(flatten_result(res)));
                        },
                    );
                } else {
                    let wallet = req.into_wallet();
                    h.call(
                        move |core, rt| rt.block_on(core.restore_wallet(wallet)),
                        move |res| {
                            let _ = tx.send(VmResult::Restore(flatten_result(res)));
                        },
                    );
                }
            }
            None => {
                let _ = tx.send(VmResult::Restore(Err(CoreError::NotStarted)));
            }
        }
    }

    /// The "Cancel" button fired while restoring (P5-FX-004b, Fable 004
    /// item a — the owner D5): the scan PAUSES through
    /// `LiveDriver::cancel_scan` — never the driver's shutdown flag (a
    /// stopped driver cannot be resumed, and it left the wallet Core
    /// created behind the form).
    ///
    /// Once the vault exists the wallet is KEPT: the lock state mirrors
    /// Core (already unlocked by `restore_wallet`), the route goes Home
    /// and Home raises the "Scan paused — Resume" banner (`resume_scan`
    /// continues the scan from its persisted batch). Before the vault
    /// exists the form comes back, as before — the words + passphrase
    /// fields clear with it (P5-FX-014); if the vault lands anyway after
    /// that (the stale result), the UI converges on the wallet through
    /// the same banner.
    pub fn cancel_restore(&mut self) {
        self.note_activity();
        let outcome = self.onboarding_restore.cancel_restore();
        match outcome {
            onboarding_restore::CancelOutcome::None => {
                // P6-X164: the form's Cancel leaves for Welcome, as Create's
                // (P6-X136) and Import's (P6-X135) do. Before, it did nothing
                // on the form and only a restart got the user out. The typed
                // name goes with it; leaving the screen wipes the password,
                // the words and the passphrase (`wipe_left_route_secrets`).
                // A form opened at the root (a cold start) lands on Welcome.
                if self.router.current() == Screen::OnboardingRestore
                    && !self.onboarding_restore.restore_in_flight()
                {
                    self.app
                        .global::<OnboardingRestoreGlobal>()
                        .set_name(SharedString::new());
                    if self.router.can_go_back() {
                        let _ = self.router.go_back();
                    } else {
                        self.router.reset_root(Screen::OnboardingWelcome);
                    }
                }
            }
            onboarding_restore::CancelOutcome::PreVault
            | onboarding_restore::CancelOutcome::PostVault => {
                // Requirement 4: the pause is queued on the command thread
                // (mpsc) — no core/driver slot lock is taken here.
                if let Some(h) = &self.handle {
                    h.cancel_scan();
                }
                // The VM wiped its mirrors; the global fields follow
                // (P5-FX-014: only the secret word material wipes).
                let o = self.app.global::<OnboardingRestoreGlobal>();
                o.set_words(SharedString::new());
                o.set_passphrase(SharedString::new());
            }
        }
        if outcome == onboarding_restore::CancelOutcome::PostVault {
            // The vault exists: converge the UI on the wallet (D5).
            self.converge_on_paused_wallet();
        }
        self.sync_all();
    }

    /// The "Import wallet" button fired (or Return on the form): validate
    /// through the VM, then `Core::restore_wallet` with the picked source
    /// (dump file / WIF / xpub — P5-A2-3 decision 1). Same call as the
    /// restore screen, and since P6-X63b the same route: Private imports
    /// in place (P2P only); Fast (the default) restarts the Core with the
    /// Electrum fast path on and creates the wallet before its startup
    /// runs (`CoreHandle::restart_then`). No startup config (only outside
    /// `main`) degrades Fast to Private, as the restore screen does.
    pub fn request_import(&mut self) {
        self.note_activity();
        let o = self.app.global::<OnboardingImportGlobal>();
        let name = o.get_name().to_string();
        // P5-FX-014 (Fable 014): the secret reads land straight in
        // `SecretString`s; the confirm + WIF copies wipe after the
        // validation (`begin_import` carried them into the frozen
        // `RestoreSource`).
        let dump_path = o.get_dump_path().to_string();
        let mut wif: SecretString = Zeroizing::new(o.get_wif().to_string());
        let xpub = o.get_xpub().to_string();
        // P7-W3: the Core wallet file's OWN password (the file's lock):
        // empty means the file has none (the VM reads it as `None`).
        let mut dat_password: SecretString = Zeroizing::new(o.get_dat_password().to_string());
        // P6-X135: a key the parser cannot read is caught BEFORE anything
        // is cleared and before the password is even read out: the field
        // says it there (the same sentence a failed import shows), the
        // form scrolls to it and focuses it, and the passwords and the
        // key stay as typed.
        if !self.onboarding_import.source_precheck(&wif, &xpub) {
            wif.zeroize();
            self.sync_all();
            return;
        }
        // P6-X148: the Core password for the new wallet too (opening the
        // file checks it), else the one chosen here, typed twice.
        let keep = self.onboarding_import.dat_keep();
        let password: SecretString = if keep {
            dat_password.clone()
        } else {
            Zeroizing::new(o.get_password().to_string())
        };
        let mut confirm: SecretString = if keep {
            dat_password.clone()
        } else {
            Zeroizing::new(o.get_confirm_password().to_string())
        };
        let Some(req) = self.onboarding_import.begin_import(
            &name,
            &password,
            &confirm,
            &dump_path,
            &wif,
            &xpub,
            &dat_password,
        ) else {
            // Invalid input: the field errors show; the typed values stay
            // so the user can fix them.
            confirm.zeroize();
            wif.zeroize();
            dat_password.zeroize();
            self.sync_all();
            return;
        };
        // In flight: the password fields clear (the VM's SecretStrings hold
        // them for the flight — P5-A2-1 decision 2). The source fields clear
        // on the result or the cancel. P7-W3: the wallet file's password
        // wipes when the request is made — the frozen RestoreSource holds
        // it from here on — masked again.
        o.set_password(SharedString::new());
        o.set_confirm_password(SharedString::new());
        o.set_dat_password(SharedString::new());
        self.onboarding_import.reset_dat_password();
        let fast_cfg = match (req.fast, &self.base_config) {
            (true, Some(base)) => Some(Self::fast_restore_config(base)),
            (true, None) => {
                tracing::warn!("import: no base config — using Private");
                self.onboarding_import.scan_as_private();
                None
            }
            (false, _) => None,
        };
        self.sync_all();
        confirm.zeroize();
        wif.zeroize(); // the frozen RestoreSource holds the key now
        dat_password.zeroize(); // and the file's password (P7-W3)
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                let wallet = req.into_wallet();
                match fast_cfg {
                    Some(cfg) => h.restart_then(
                        cfg,
                        move |core, rt| rt.block_on(core.restore_wallet(wallet)),
                        move |res| {
                            let _ = tx.send(VmResult::Import(flatten_result(res)));
                        },
                    ),
                    None => h.call(
                        move |core, rt| rt.block_on(core.restore_wallet(wallet)),
                        move |res| {
                            let _ = tx.send(VmResult::Import(flatten_result(res)));
                        },
                    ),
                }
            }
            None => {
                let _ = tx.send(VmResult::Import(Err(CoreError::NotStarted)));
            }
        }
    }

    /// P6-X145: "Choose dump file…" (the dump source only): the system's
    /// Open dialog — the restore form's `choose-requested` model: its
    /// filters (text files, then every file), its `NO_DIALOG` sentence on
    /// an ask that could not open, and the lock while it is up (the button
    /// and the field disable; the window is the dialog's parent). The file
    /// is never read here — its path goes to Core as today; nothing is
    /// logged. P7-W3: the same row serves the wallet file too — its filters
    /// are `wallet.dat` and Core's dated backups of it (then every file) and
    /// its button says "Choose wallet
    /// file…"; the filter follows the picked source.
    pub fn import_choose_requested(&mut self) {
        self.note_activity();
        if self.onboarding_import.choose_busy() || self.onboarding_import.import_in_flight() {
            return; // the button is disabled anyway — belt and braces
        }
        self.onboarding_import.choose_dump_requested();
        self.sync_onboarding_import();
        let tx = self.results_tx.clone();
        // P7-W3: the shared row's filters follow the picked source.
        let filters = if self.onboarding_import.source_sel() == onboarding_import::Source::WalletDat
        {
            onboarding_import::OnboardingImportVm::IMPORT_WALLET_DAT_FILTERS
        } else {
            onboarding_import::OnboardingImportVm::IMPORT_DUMP_FILTERS
        };
        self.file_dialog.open_file(
            self.app.window(),
            &filters,
            Box::new(move |chosen| {
                let _ = tx.send(VmResult::ImportChoose(chosen));
            }),
        );
    }

    /// P6-X145: the dump-file Open dialog answered. A file fills the field
    /// (it stays editable), clears its error and moves the focus to the
    /// form's next field (the VM's choice sequence); a cancel changes
    /// nothing; a dialog that could not open says what the backup form
    /// says, on the field's line; a path inside the app's data folder is
    /// refused like the backup form's Save target (the field keeps its
    /// text and gets that sentence).
    fn import_dump_chosen(&mut self, chosen: Option<std::path::PathBuf>) {
        let available = self.file_dialog.available();
        let data = self.save_guard_dir();
        let inside = chosen
            .as_ref()
            .is_some_and(|p| file_dialog::in_data_folder(p, data.as_deref()));
        let filled = self
            .onboarding_import
            .import_file_chosen(chosen, available, inside);
        if let Some(p) = &filled {
            let o = self.app.global::<OnboardingImportGlobal>();
            o.set_dump_path(SharedString::from(p.to_string_lossy().into_owned()));
        }
        self.sync_all();
    }

    /// The "Cancel" button fired while importing (P5-FX-004b, import
    /// parity): the scan PAUSES through `LiveDriver::cancel_scan` — never
    /// the driver's shutdown flag.
    ///
    /// Once the vault exists the wallet is KEPT (the owner D5): the lock
    /// state mirrors Core, the route goes Home with the "Scan paused —
    /// Resume" banner. Before that the form comes back — the WIF field
    /// clears and its reveal toggle goes back to masked (P5-FX-014; the
    /// name / path / xpub / password stay for the retry).
    pub fn cancel_import(&mut self) {
        self.note_activity();
        let outcome = self.onboarding_import.cancel_import();
        match outcome {
            onboarding_import::CancelImportOutcome::None => {
                // P6-X135: the form-step Cancel is this form's Escape —
                // every secret field clears and the form comes back to
                // Welcome (a wrong entry is not a reason to be stuck).
                if self.router.current() == Screen::OnboardingImport && self.router.can_go_back() {
                    let _ = self.router.go_back();
                }
            }
            onboarding_import::CancelImportOutcome::PreVault
            | onboarding_import::CancelImportOutcome::PostVault => {
                // Requirement 4: the pause is queued on the command thread
                // (mpsc) — no core/driver slot lock is taken here.
                if let Some(h) = &self.handle {
                    h.cancel_scan();
                }
                // P5-FX-014: the WIF is secret key material — it wipes on
                // cancel (the VM holds no copy; the LineEdit is the field).
                // P7-W3: the wallet file's own password wipes with it
                // (already gone when the request was made — belt and
                // braces, masked again).
                let o = self.app.global::<OnboardingImportGlobal>();
                o.set_wif(SharedString::new());
                o.set_wif_revealed(false);
                o.set_dat_password(SharedString::new());
                self.onboarding_import.reset_dat_password();
            }
        }
        if outcome == onboarding_import::CancelImportOutcome::PostVault {
            // The vault exists: converge the UI on the wallet (D5).
            self.converge_on_paused_wallet();
        }
        self.sync_all();
    }

    /// The import flow finished (success): the route goes to the SERVICES
    /// screen (P5-A2-3 decision 2 — services comes after create/restore/
    /// import; before a wallet exists `set_settings` returns `NoWallet`,
    /// Fable 046). The imported wallet is already unlocked in Core: mirror
    /// it in the lock VM (same shape as the create/restore flow's end).
    pub fn finish_import(&mut self) {
        let _ = self.lock.apply_unlock(Ok(()));
        self.sections.lock.dirty = true;
        // P6-V41b: the wallet now exists — the services load goes out at once.
        self.services_retry.reset();
        // P6-AS9b: the create form starts over with it.
        self.asset_create_forget_wallet();
        // P6-X110: and the sync bar.
        self.home.bar_mut().reset();
        // P6-V21: Home offers two-step unlock next (the nudge card).
        self.arm_two_step_nudge();
        // P6-X118: and says so when a long scan goes on there.
        self.home
            .arm_scan_notice(self.onboarding_import.fallback_line());
        self.router.navigate(Screen::OnboardingServices);
    }

    /// Auto-load the wallet's settings while the services screen is shown
    /// (P5-A2-3 decision 2): fired from the pump until the load lands, so
    /// a wallet that arrives later (e.g. imported while the app is open)
    /// lights the screen up without a reload click. Before any wallet
    /// exists the load fails with `NoWallet` (Fable 046) and the retry
    /// continues — P6-V41b (finding 069 item 2): backing off in pump passes
    /// (2, 4, 8 … up to 50 ticks, 10 s) instead of five loads a second; a
    /// created wallet (`finish_onboarding` / `finish_restore` /
    /// `finish_import`) retries at once.
    pub fn autoload_services(&mut self) {
        if self.router.current() != Screen::OnboardingServices {
            return;
        }
        if !self.services_retry.ready() {
            return;
        }
        if !self.onboarding_services.begin_load() {
            return;
        }
        self.settings_loads += 1;
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.settings()),
                    move |res| {
                        let _ = tx.send(VmResult::SettingsLoad(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SettingsLoad(Err(CoreError::NotStarted)));
            }
        }
    }

    /// The "Done" button fired on the services screen (or Return): if a
    /// save already landed, route Home; otherwise fire the
    /// `Core::set_settings` save (the result routes Home when it lands —
    /// `pump_results`).
    pub fn request_services_done(&mut self) {
        self.note_activity();
        if self.onboarding_services.saved() {
            self.finish_services();
            self.sync_all();
            return;
        }
        let Some(payload) = self.onboarding_services.begin_save() else {
            // Nothing to save (no wallet loaded yet): the error line shows
            // (Fable 046), the toggles keep their values.
            self.sync_all();
            return;
        };
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.set_settings(payload)),
                    move |res| {
                        let _ = tx.send(VmResult::SettingsSave(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SettingsSave(Err(CoreError::NotStarted)));
            }
        }
    }

    /// The services screen finished (the save landed): onboarding is DONE —
    /// Home becomes the ROOT (`[Home]`; the stack the flow climbed,
    /// `[Welcome, …]`, is discarded so Escape on Home stays on Home —
    /// P5-FX-002a item 3). Before it was a plain push, leaving the
    /// onboarding screens under Home.
    pub fn finish_services(&mut self) {
        self.router.reset_root(Screen::Home);
        // Onboarding opens on Home (P5-FX-012 items 1–2): seed the rows and
        // refresh the price there too.
        self.enter_home();
        self.sync_all();
    }

    /// The restore flow finished (success): the route goes to the SERVICES
    /// screen, exactly as import ends (P5-FX-002a item 5 — services comes
    /// after create/restore/import, PLAN §6.10; before, restore skipped
    /// straight to Home). The restored wallet counts as unlocked (already
    /// unlocked in Core — the same shape as the create flow's end).
    pub fn finish_restore(&mut self) {
        // The restored wallet is already unlocked in Core: mirror it in the
        // lock VM (its only public transition is the unlock result shape).
        let _ = self.lock.apply_unlock(Ok(()));
        self.sections.lock.dirty = true;
        // P6-V41b: the wallet now exists — the services load goes out at once.
        self.services_retry.reset();
        // P6-AS9b: the create form starts over with it.
        self.asset_create_forget_wallet();
        // P6-X110: and the sync bar.
        self.home.bar_mut().reset();
        // P6-V21: Home offers two-step unlock next (the nudge card).
        self.arm_two_step_nudge();
        // P6-X118: and says so when a long scan goes on there.
        self.home
            .arm_scan_notice(self.onboarding_restore.fallback_line());
        self.router.navigate(Screen::OnboardingServices);
    }

    /// A cancel kept the wallet (P5-FX-004b, the owner D5): the vault exists
    /// in Core — already UNLOCKED by `restore_wallet`/`import_wallet` — so
    /// mirror it in the lock VM (its only public transition is the
    /// unlock-result shape, the same as `finish_restore`), go Home, and
    /// raise Home's "Scan paused — Resume" banner. The scan is PAUSED
    /// (never stopped); the banner's Resume calls
    /// `LiveDriver::resume_scan` and the scan continues from its last
    /// persisted batch (P5-FX-004a), settling via the next `Sync` in
    /// `handle_flush`.
    pub fn converge_on_paused_wallet(&mut self) {
        let _ = self.lock.apply_unlock(Ok(()));
        self.sections.lock.dirty = true;
        self.home.set_paused_scan(true);
        self.sections.home.dirty = true;
        self.navigate(Screen::Home);
    }

    /// Home's "Scan paused — Resume" banner fired (P5-FX-004b): resume the
    /// paused scan — queued on the command thread like cancel
    /// (requirement 4: never takes the slot locks `restart` holds). The
    /// banner clears here; the next `Sync` reaching its target clears it
    /// too, so a resume that is already caught up stays converged.
    pub fn resume_scan(&mut self) {
        self.note_activity();
        if let Some(h) = &self.handle {
            h.resume_scan();
        }
        self.home.set_paused_scan(false);
        self.sync_all();
    }

    /// The onboarding create flow finished (verify complete): the route goes
    /// to the SERVICES screen (P5-FX-002a item 5 — services comes after
    /// create/restore/import, PLAN §6.10; before, create skipped straight
    /// to Home), the created wallet counts as unlocked (so auto-lock
    /// watches it) and the create VM resets — every secret field clears
    /// (decision 2).
    pub fn finish_onboarding(&mut self) {
        self.onboarding_create.confirm_leave();
        self.sections.onboarding_create.dirty = true;
        // The created wallet is already unlocked in Core: mirror it in the
        // lock VM (its only public transition is the unlock result shape).
        let _ = self.lock.apply_unlock(Ok(()));
        self.sections.lock.dirty = true;
        // P6-V41b: the wallet now exists — the services load goes out at once.
        self.services_retry.reset();
        // P6-AS9b: the create form starts over with it.
        self.asset_create_forget_wallet();
        // P6-X110: and the sync bar.
        self.home.bar_mut().reset();
        // P6-V21: Home offers two-step unlock next (the nudge card).
        self.arm_two_step_nudge();
        self.router.navigate(Screen::OnboardingServices);
    }

    /// Apply the pending `Core` results (drained; returns whether anything
    /// was applied). The real app calls it from the 200 ms tick
    /// ([`AppVm::on_auto_lock_tick`]); tests call it directly.
    #[must_use]
    pub fn pump_results(&mut self) -> bool {
        // The services screen auto-loads its settings (Fable 046 — retrying
        // while it is shown, so a wallet that arrives later lights it up;
        // a failing load backs off, P6-V41b).
        self.autoload_services();
        // The settings screen's services section does the same (P5-B3-1b:
        // the shared VM re-reads the wallet on every visit).
        self.autoload_settings_services();
        // P6-X39: Home looks the price up again on schedule.
        self.autoload_price();
        let mut any = false;
        while let Ok(r) = self.results_rx.try_recv() {
            any = true;
            match r {
                VmResult::Unlock(res) => {
                    self.sections.lock.dirty = true;
                    let ok = self.lock.apply_unlock(res);
                    // Both boxes empty on every outcome (P6-V19a, 008/009).
                    let lg = self.app.global::<LockGlobal>();
                    lg.set_password(SharedString::new());
                    lg.set_code(SharedString::new());
                    let weak = self.unlock_weak;
                    if ok {
                        self.note_unlock_password_strength(weak);
                        // P6-V21: the lock line after a reset has done its
                        // job.
                        self.second_factor_on_unlock();
                        // P6-X22 (a5 Fable F4): an unlock that lands over the
                        // reset form closes it first (its boxes empty), so
                        // the pop below takes the lock screen off too and
                        // the idle timer runs again.
                        self.close_lock_reset_form();
                        // Back where you were (decision 3): pop the lock
                        // screen. A ROOT Lock (the app opened on it —
                        // P5-FX-001) has nothing under it: Home becomes the
                        // new root, so Escape on Home stays on Home instead
                        // of popping back to the lock screen.
                        //
                        // P6-X04 (finding 119): a send that confirmed
                        // behind the lock screen finishes now — the stack
                        // resets to [Home] with the "Sent …" toast, as it
                        // would have without the lock.
                        if let Some(txid) = self.sent_while_locked.take() {
                            self.push_toast(Toast {
                                kind: ToastKind::Info,
                                message: send::sent_toast_message(txid),
                                sticky: false,
                            });
                            self.router.reset_root(Screen::Home);
                        } else if self.router.can_go_back() {
                            let _ = self.router.go_back();
                        } else {
                            self.router.reset_root(Screen::Home);
                        }
                        // P6-X21: a send left broadcasting by the lock is
                        // still out — the forms stay frozen until it lands.
                        if self.left_while_sending {
                            self.push_toast(Toast {
                                kind: ToastKind::Info,
                                message: crate::i18n::tr(SEND_STILL_RUNNING).into_owned(),
                                sticky: false,
                            });
                        }
                        // P6-X31 (fix-check a2 Fable F2): the refusal of a
                        // send that landed behind the lock screen.
                        if let Some(message) = self.refusal_while_locked.take() {
                            self.push_toast(Toast {
                                kind: ToastKind::Error,
                                message,
                                sticky: false,
                            });
                        }
                        // P6-X13 item 2: the lock dropped an open Save
                        // dialog's answer — say so once, now.
                        if std::mem::take(&mut self.save_lost_to_lock) {
                            self.push_toast(Toast {
                                kind: ToastKind::Warning,
                                message: crate::i18n::tr(file_dialog::LOCKED_WHILE_SAVING)
                                    .into_owned(),
                                sticky: false,
                            });
                        }
                        // Unlock lands on Home (P5-FX-012 items 1–2): seed
                        // its rows and refresh the price there too —
                        // `go_back` may return to another screen, but a
                        // wallet that just unlocked always shows its
                        // recent activity next.
                        self.enter_home();
                        // P6-AS9b: back on an asset page, what the wallet
                        // owns is read again (a locked one answered nothing,
                        // and a send may have landed behind the lock); back
                        // on the create form, its rows.
                        match self.router.current() {
                            Screen::Assets | Screen::AssetDetail => self.issue_assets(),
                            Screen::AssetCreate => self.enter_asset_create(),
                            // P6-X130: the lock emptied the page.
                            Screen::Futures => self.enter_futures(),
                            _ => {}
                        }
                        // P6-X44 C2: an input consolidation's "run again"
                        // notice that came behind the lock screen shows now
                        // (last, so its OK button takes the focus).
                        self.tools_on_unlock();
                    } else {
                        // Wrong password: the error shows, the field cleared
                        // above, focus stays in the field.
                        self.app.invoke_focus_lock_field();
                    }
                }
                VmResult::LockStatus(st) => {
                    self.sections.lock.dirty = true;
                    self.lock.apply_status(&st, Instant::now());
                    // P6-V19c: the Security page's switch and code boxes
                    // follow an unlocked status (a locked one is ignored).
                    self.security.apply_status(&st);
                    self.sync_security();
                    // P6-V21: the reset form's kind and the nudge's two-step
                    // state.
                    self.second_factor_note_status(&st);
                }
                VmResult::Lock => {
                    self.sections.lock.dirty = true;
                    self.lock.apply_lock();
                    self.show_lock();
                    // P6-X143: the activity's dates list and wheels' card
                    // close with the lock.
                    self.app.global::<ActivityGlobal>().set_dates_open(false);
                    if self.activity.picking() != 0 {
                        self.activity.set_picking(0);
                        self.sync_activity();
                    }
                }
                VmResult::Create(res) => {
                    self.sections.onboarding_create.dirty = true;
                    // The call returned: the typed password/confirm clear in
                    // BOTH outcomes (decision 2; the VM's SecretString clears
                    // inside apply_create).
                    let o = self.app.global::<OnboardingGlobal>();
                    o.set_password(SharedString::new());
                    o.set_confirm_password(SharedString::new());
                    let _ = self.onboarding_create.apply_create(res);
                }
                VmResult::CheckWords(check_gen, res) => {
                    self.sections.onboarding_restore.dirty = true;
                    match res {
                        Ok(inner) => {
                            self.onboarding_restore.apply_check_words(check_gen, inner);
                        }
                        // Command-thread failure: leave the phrase
                        // unchecked (the counter keeps "checking…"); the
                        // next edit re-checks.
                        Err(e) => {
                            tracing::error!("check_words transport: {e:?}");
                            self.onboarding_restore.abort_check(check_gen);
                        }
                    }
                }
                VmResult::Restore(res) => {
                    self.sections.onboarding_restore.dirty = true;
                    // The typed password / confirm clears on both outcomes
                    // (the VM's SecretString cleared inside apply_restore).
                    let o = self.app.global::<OnboardingRestoreGlobal>();
                    o.set_password(SharedString::new());
                    o.set_confirm_password(SharedString::new());
                    match self.onboarding_restore.apply_restore(res) {
                        onboarding_restore::RestoreOutcome::ScanRunning => {
                            // The vault exists; P5-FX-004b item 2 keeps the
                            // screen up through the first scan — real
                            // progress line + Cancel. The words and
                            // passphrase fields clear now: they are no
                            // longer needed and the form leaves on settle
                            // or cancel (P5-FX-014 material).
                            o.set_words(SharedString::new());
                            o.set_passphrase(SharedString::new());
                        }
                        onboarding_restore::RestoreOutcome::PausedConverge => {
                            // A cancel returned the form but the wallet
                            // arrived anyway (Fable 004): converge on the
                            // wallet — Home + the paused banner (the
                            // cancel paused the scan; Resume continues it).
                            o.set_words(SharedString::new());
                            o.set_passphrase(SharedString::new());
                            self.converge_on_paused_wallet();
                        }
                        onboarding_restore::RestoreOutcome::None => {
                            // Failure: the form comes back (the VM holds the
                            // error). A cancel that ran before the result
                            // may have left the driver PAUSED — `scan_pause`
                            // persists across scans (P5-FX-004a), so clear
                            // it: the retry must not inherit a pause with
                            // no banner to explain it.
                            if let Some(h) = &self.handle {
                                h.resume_scan();
                            }
                        }
                    }
                }
                VmResult::Import(res) => {
                    self.sections.onboarding_import.dirty = true;
                    // The typed password/confirm clear in BOTH outcomes (the
                    // VM's SecretString clears inside apply_import).
                    let o = self.app.global::<OnboardingImportGlobal>();
                    o.set_password(SharedString::new());
                    o.set_confirm_password(SharedString::new());
                    match self.onboarding_import.apply_import(res) {
                        onboarding_import::ImportOutcome::ScanRunning => {
                            // The vault exists; P5-FX-004b item 2 keeps the
                            // screen up through the first scan (real
                            // progress line + Cancel). The SOURCE fields clear —
                            // the WIF is secret key material (closed lane)
                            // and the dump path / xpub have done their job.
                            o.set_dump_path(SharedString::new());
                            o.set_wif(SharedString::new());
                            o.set_xpub(SharedString::new());
                            // P7-W3: the wallet file's password too (already
                            // wiped when the request was made — belt and
                            // braces, masked again).
                            o.set_dat_password(SharedString::new());
                            self.onboarding_import.reset_dat_password();
                        }
                        onboarding_import::ImportOutcome::PausedConverge => {
                            // A cancel returned the form but the wallet
                            // arrived anyway (Fable 004): converge on the
                            // wallet — Home + the paused banner.
                            o.set_dump_path(SharedString::new());
                            o.set_wif(SharedString::new());
                            o.set_xpub(SharedString::new());
                            o.set_dat_password(SharedString::new());
                            self.onboarding_import.reset_dat_password();
                            self.converge_on_paused_wallet();
                        }
                        onboarding_import::ImportOutcome::None => {
                            // Failure: the form comes back (the VM holds the
                            // error). Clear a stale pause a cancel may have
                            // left — `scan_pause` persists across scans
                            // (P5-FX-004a); the retry must not inherit it.
                            if let Some(h) = &self.handle {
                                h.resume_scan();
                            }
                        }
                    }
                }
                VmResult::SettingsLoad(res) => {
                    self.sections.onboarding_services.dirty = true;
                    // The VM maps `NoWallet` (Fable 046) to the error line;
                    // a later pump retries the load while the screen stays
                    // showing, after the back-off (P6-V41b).
                    if res.is_ok() {
                        self.services_retry.reset();
                        // P6-X105: the settings landed — read the name-check
                        // switch for the screen's new card (once per entry:
                        // the load guard keeps this arm one-shot per visit).
                        self.read_name_check();
                    } else {
                        self.services_retry.failed();
                    }
                    self.onboarding_services.apply_load(res);
                }
                VmResult::SettingsSave(res) => {
                    self.sections.onboarding_services.dirty = true;
                    // P6-X21-R (X21-N2): a save that lands behind the lock
                    // screen moves no route (Home would replace the lock
                    // screen over a locked wallet). The screen is marked
                    // saved; after the unlock its button routes Home.
                    if self.onboarding_services.apply_save(res) && !self.lock_screen_up() {
                        self.finish_services();
                    }
                }
                VmResult::SettingsServicesLoad(res) => {
                    self.sections.settings.dirty = true;
                    // The shared VM maps `NoWallet` (Fable 046) to the error
                    // line; a later pump retries the load while the screen
                    // stays showing (P5-B3-1b), after the back-off (P6-V41b).
                    if res.is_ok() {
                        self.settings_retry.reset();
                    } else {
                        self.settings_retry.failed();
                    }
                    self.settings.apply_services_load(res);
                    self.sync_settings();
                }
                VmResult::SettingsServicesSave(res) => {
                    self.sections.settings.dirty = true;
                    // P6-X39: the price toggle may have moved: look again now
                    // (off hides the line at once, on brings it back). The
                    // currency is unchanged, so the figure stays until the
                    // answer lands.
                    if res.is_ok() {
                        self.restart_price_lookup(false);
                    }
                    match self.settings.apply_services_save(res) {
                        // A change made meanwhile is saved now.
                        Some(true) if self.settings.services().unsaved() => {
                            self.request_services_save();
                        }
                        Some(false) => self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: self.settings.services().error().to_owned(),
                            sticky: false,
                        }),
                        _ => {}
                    }
                    self.sync_settings();
                }
                VmResult::WordsExport(res) => {
                    // The export landed (P5-B3-2): success moves the words
                    // into the VM's zeroized storage (the grid shows); a
                    // refusal shows the error and clears the password field
                    // once (the sync consumes the latch).
                    //
                    // P6-X04 (finding 121): the words are taken only on the
                    // Security page that asked for them. A result whose
                    // request was dropped (a lock, a new visit), or one
                    // that lands on any other route (the lock screen is
                    // one), is thrown away — `res` zeroizes on drop.
                    if self.stale_words_results > 0 {
                        self.stale_words_results -= 1;
                        drop(res);
                    } else if self.router.current() == Screen::SettingsSecurity {
                        self.security.apply_show_words(res);
                        self.sync_security();
                    } else {
                        drop(res);
                        self.security.cancel_show_words();
                        self.sync_security();
                    }
                }
                VmResult::PasswordChange(res) => {
                    // The change landed (P5-B3-2): success → a toast; either
                    // way the fields clear once (the sync consumes the
                    // latch — decision 2).
                    let ok = self.security.apply_change_password(res);
                    if ok {
                        self.push_toast(Toast {
                            kind: ToastKind::Success,
                            message: crate::i18n::tr("Password changed").into_owned(),
                            sticky: false,
                        });
                    }
                    self.sync_security();
                }
                VmResult::AskAgain(res) => {
                    // P6-V19c: success moves the switch to Core's value and
                    // closes the prompt; a refusal keeps it and says so.
                    // Either way the prompt's boxes empty (the latch).
                    self.security.apply_set_ask_again(res);
                    self.sync_security();
                }
                VmResult::UpdateCheck(info) => {
                    // The About screen's check landed (P5-B3-2 decision 4):
                    // the VM re-checks the URL before the link line renders.
                    self.about.apply_update(info);
                    self.sync_about();
                }
                VmResult::ActivityPage {
                    generation,
                    asset_id,
                    rows,
                } => {
                    self.sections.activity.dirty = true;
                    self.apply_activity_page_at(generation, asset_id, &rows);
                }
                VmResult::ActivityLabelRefresh { asset_id, rows } => {
                    self.sections.activity.dirty = true;
                    self.apply_activity_label_refresh(asset_id, &rows);
                }
                VmResult::ActivityAux {
                    futures,
                    assets,
                    kinds,
                } => {
                    self.sections.activity.dirty = true;
                    if let Some(k) = kinds {
                        self.activity.note_kinds(k);
                    }
                    self.apply_aux(futures, assets);
                }
                VmResult::ActivityError => {
                    // The aux call died on the command thread: the user sees
                    // one toast, not a crash and not a secret. No page was
                    // counted for it, so the paging state is untouched.
                    self.push_toast(activity_error_toast());
                }
                VmResult::ActivityPageError {
                    generation,
                    asset_id,
                } => {
                    self.sections.activity.dirty = true;
                    self.apply_activity_page_error(generation, asset_id);
                }
                VmResult::TxDetail { detail } => {
                    self.sections.tx_detail.dirty = true;
                    self.apply_tx_detail(detail);
                }
                VmResult::Futures {
                    locks,
                    tip,
                    history,
                } => {
                    self.sections.futures.dirty = true;
                    self.apply_futures(locks, tip, history);
                }
                VmResult::FuturesError => {
                    // A futures call died on the command thread: the screen
                    // keeps its last rows (or stays empty); one toast.
                    self.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: crate::i18n::tr("Failed to load futures locks").into_owned(),
                        sticky: false,
                    });
                }
                VmResult::FutureBadges { locks } => {
                    self.badges_in_flight = false;
                    if let Some(locks) = locks {
                        self.apply_future_badges(locks);
                    }
                }
                VmResult::Currency(res) => {
                    self.sections.settings.dirty = true;
                    // The currency persist landed (P5-B3-1 decision 2): a
                    // failure reverts the previous value (the VM does it)
                    // and toasts. (The sender already flattened the
                    // double result.)
                    if let Some(msg) = self.settings.settle_currency(&res) {
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr_dyn(&msg),
                            sticky: false,
                        });
                    }
                    // P6-X39: a saved currency makes Home's figure stale —
                    // `≈ —` holds the line and the new lookup goes out now
                    // (before, Home kept the old figure up to 5 min, then
                    // a failed lookup hid it for good).
                    if res.is_ok() {
                        self.restart_price_lookup(true);
                    }
                    self.sync_settings();
                }
                VmResult::NetworkRestart(res) => {
                    self.sections.settings.dirty = true;
                    self.on_network_restart_result(res);
                }
                VmResult::Receive(res) => {
                    self.sections.receive.dirty = true;
                    self.apply_receive(res);
                }
                VmResult::ReceivePanel(panel) => {
                    self.sections.receive.dirty = true;
                    self.receive.show_panel(panel);
                    self.sync_receive();
                }
                VmResult::ReceiveCopy(res) => match res {
                    Ok(()) => {
                        self.push_toast(Toast {
                            kind: ToastKind::Success,
                            message: crate::i18n::tr("Address copied").into_owned(),
                            sticky: false,
                        });
                    }
                    Err(e) => {
                        tracing::error!("receive copy failed: {e}");
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr("Copy failed").into_owned(),
                            sticky: false,
                        });
                    }
                },
                VmResult::LinkCopy(res) => match res {
                    Ok(()) => {
                        self.push_toast(Toast {
                            kind: ToastKind::Success,
                            message: crate::i18n::tr("Payment link copied").into_owned(),
                            sticky: false,
                        });
                    }
                    Err(e) => {
                        tracing::error!("payment link copy failed: {e}");
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr("Copy failed").into_owned(),
                            sticky: false,
                        });
                    }
                },
                VmResult::ReceiveList {
                    page,
                    limit,
                    append,
                } => {
                    self.sections.receive.dirty = true;
                    self.apply_receive_list(page, limit, append);
                }
                VmResult::ReceiveLabel {
                    address,
                    label,
                    result,
                } => {
                    self.sections.receive.dirty = true;
                    self.apply_receive_label(&address, label, result);
                }
                VmResult::TxidCopy(res) => match res {
                    Ok(()) => {
                        self.push_toast(Toast {
                            kind: ToastKind::Success,
                            message: crate::i18n::tr("Transaction id copied").into_owned(),
                            sticky: false,
                        });
                    }
                    Err(e) => {
                        tracing::error!("txid copy failed: {e}");
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr("Copy failed").into_owned(),
                            sticky: false,
                        });
                    }
                },
                VmResult::RowMenuDetail { txid, detail } => {
                    self.apply_row_menu_detail(&txid, detail);
                }
                VmResult::RowMenuCopy { which, result } => {
                    use row_menu::CopyWhich;
                    match (which, result) {
                        (CopyWhich::Address, Ok(())) => {
                            self.push_toast(Toast {
                                kind: ToastKind::Success,
                                message: crate::i18n::tr("Address copied").into_owned(),
                                sticky: false,
                            });
                        }
                        (CopyWhich::Amount, Ok(())) => {
                            self.push_toast(Toast {
                                kind: ToastKind::Success,
                                message: crate::i18n::tr("Amount copied").into_owned(),
                                sticky: false,
                            });
                        }
                        (which, Err(e)) => {
                            tracing::error!("row menu copy failed ({which:?}): {e}");
                            self.push_toast(Toast {
                                kind: ToastKind::Error,
                                message: crate::i18n::tr("Copy failed").into_owned(),
                                sticky: false,
                            });
                        }
                    }
                }
                VmResult::AddressBook(res) => {
                    self.sections.address_book.dirty = true;
                    self.apply_address_book(res);
                }
                VmResult::BookWrite(res) => {
                    self.sections.address_book.dirty = true;
                    self.apply_book_write(res);
                }
                VmResult::BookOwnList {
                    page,
                    limit,
                    append,
                } => {
                    self.sections.address_book.dirty = true;
                    self.apply_book_own_list(page, limit, append);
                }
                VmResult::BookCopy { mine, result } => self.apply_book_copy(mine, result),
                VmResult::TxLabel { result } => {
                    self.sections.tx_detail.dirty = true;
                    self.apply_tx_label(result);
                }
                VmResult::Assets {
                    balances,
                    sources,
                    owned,
                    recent,
                    tip,
                } => {
                    self.sections.assets.dirty = true;
                    if let Some(owned) = owned {
                        self.assets.set_owned(owned);
                    }
                    self.apply_assets(balances, sources);
                    self.apply_recent_assets(recent, tip);
                    self.assets_fetch_landed();
                }
                VmResult::MintDraft { asset_id, res } => {
                    self.sections.assets.dirty = true;
                    // As `AssetDraft` below (P6-X21): a draft that lands
                    // behind the lock screen opens nothing.
                    if res.is_ok() && self.lock_screen_up() {
                        self.drop_late_asset_draft();
                    } else {
                        self.apply_mint_draft(&asset_id, *res);
                    }
                }
                VmResult::AssetsError => {
                    self.sections.assets.dirty = true;
                    self.apply_assets_error();
                    self.assets_fetch_landed();
                }
                VmResult::AssetDraft(res) => {
                    self.sections.assets.dirty = true;
                    // P6-X21 (delta review a5 F3): a draft that lands after
                    // a lock opens nothing — the lock screen stays, the
                    // draft is dropped and the form unfreezes (Core forgot
                    // the draft when it locked). A failure keeps its toast.
                    if res.is_ok() && self.lock_screen_up() {
                        self.drop_late_asset_draft();
                    } else {
                        self.apply_asset_draft(res);
                    }
                }
                VmResult::AssetPreview { asset_id, outcome } => {
                    self.sections.assets.dirty = true;
                    self.apply_asset_preview(asset_id, outcome);
                }
                VmResult::AssetVerify { asset_id, outcome } => {
                    self.sections.assets.dirty = true;
                    self.apply_asset_verify(asset_id, outcome);
                }
                VmResult::ReviewSheetClosed => {
                    // The asset sheet's confirm landed (posted through the
                    // channel by the event-loop closure — an `Rc<AppVm>` is
                    // not `Send`): a success's `SendConfirmed`, queued just
                    // before, already moved the ROUTER to Home (the closure
                    // itself writes no route: `finish_confirm` runs with
                    // `via_channel`); bring the router top in line (a no-op
                    // for the plain sheet — it never pushes SendReview).
                    // P6-X04 (119): not while the lock screen is up.
                    if !self.lock_screen_up() {
                        self.review_sheet_closed();
                    }
                }
                VmResult::SendSheetOpen { future } => {
                    // P5-FX-010: the send sheet's open rides the result
                    // channel too — the router pushes the sheet route on
                    // top of the form's, so this pump's sync_all writes
                    // the sheet route (10 / 11) instead of the form's.
                    //
                    // P6-X04 (finding 119): a draft that lands after a lock
                    // opens nothing — the lock screen stays, the draft is
                    // dropped and the form un-busies (Core forgot the draft
                    // when it locked).
                    //
                    // P6-W36 (X21-R R-N2): a future rebuild is started on a
                    // sheet. When its result lands after the sheet went
                    // (Escape, Cancel, Home), it opens nothing: the cancel
                    // already dropped the rebuild's terms, so route 11 would
                    // show a draft Core built as a Future with no lock line,
                    // over wherever the user is. `apply_draft_result` drops
                    // the draft itself (the review VM is no longer building).
                    //
                    // P6-X54 (a5 Fable F2, T6b): the same for a plain draft
                    // (Next, or the Priority review), which opens only over
                    // its form: one that lands after the user left route 9
                    // (Home, Escape, another route) is dropped like a stale
                    // one: no sheet, the form's guard ends.
                    let sheet_on_top = matches!(
                        self.router.current(),
                        Screen::SendReview | Screen::SendReviewFuture
                    );
                    if self.lock_screen_up() || (!future && self.router.current() != Screen::Send) {
                        self.drop_late_send_sheet();
                    } else if future && !(sheet_on_top && self.review_holds_future_draft()) {
                        // P6-W36 + P6-X31 (fix-check a2 Fable F1): the sheet
                        // went (no sheet route on top), or the rebuilt draft
                        // landed and then the sheet was left before this
                        // pump (no future draft on the sheet): the future
                        // route stays closed.
                    } else {
                        self.send_sheet_opened(future);
                    }
                }
                VmResult::SendSheetClosed => {
                    // P5-FX-010: a send sheet closed (cancel / Escape / a
                    // non-password confirm error): pop the sheet route
                    // back to the form and drop the sheet's state.
                    self.send_sheet_cancelled();
                    self.sync_all();
                }
                VmResult::SpendStatus(res) => {
                    // P6-V19b: the sheet mode and the tooltip text follow.
                    self.apply_spend_status(res);
                }
                VmResult::SpendWindowShut { code_required } => {
                    // P6-V19b: the box shows, the status is read again.
                    self.spend_window_shut(code_required);
                }
                VmResult::SendConfirmed { txid } => {
                    // P5-FX-010: a send confirmed — the "Sent …" toast
                    // queues (it shows the txid as first 8…last 8), and
                    // the completed flow leaves the form's route behind:
                    // the stack resets to [Home] and Home re-seeds.
                    //
                    // P6-X04 (finding 119): a broadcast takes up to 30 s.
                    // When the wallet locked meanwhile, the lock screen
                    // stays (the auto-lock tick would never put it back);
                    // the toast and the move to Home wait for the unlock.
                    if self.lock_screen_up() {
                        self.sent_while_locked = Some(txid);
                    } else {
                        self.push_toast(Toast {
                            kind: ToastKind::Info,
                            message: send::sent_toast_message(txid),
                            sticky: false,
                        });
                        self.send_confirmed();
                    }
                }
                VmResult::SendErrorToast(m) => {
                    // P5-FX-010: a draft / broadcast failure's message —
                    // the queue shows it (a direct write could be hidden
                    // early by a later sync_all). P6-X53 (review C1): a
                    // refusal whose record was kept says "may still go
                    // through", so it stays until dismissed like the
                    // warning-path caveats (a re-send could pay twice).
                    let sticky = is_send_caveat(&m);
                    self.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: m,
                        sticky,
                    });
                }
                VmResult::SendSentToast { txid } => {
                    // P6-X31-d1 (C4): the toast only; no route change.
                    self.push_toast(Toast {
                        kind: ToastKind::Info,
                        message: send::sent_toast_message(txid),
                        sticky: false,
                    });
                }
                VmResult::ConfirmLanded { refusal } => self.confirm_landed(refusal),
                VmResult::Tools(r) => self.apply_tools_result(r),
                VmResult::AssetCreate(r) => self.apply_asset_create_result(r),
                VmResult::SecondFactor(r) => self.apply_second_factor_result(r),
                VmResult::Backup(r) => self.apply_backup_result(r),
                VmResult::Export(r) => self.apply_export_result(r),
                VmResult::ImportChoose(chosen) => self.import_dump_chosen(chosen),
                VmResult::Collateral(r) => self.apply_collateral_result(r),
                VmResult::SendDraftFailed {
                    epoch,
                    message,
                    too_large,
                } => {
                    // P6-X47 (P6-X31-d2 C2): a Next draft's failure shows
                    // only while the form's send count is still the one
                    // its Next read — checked here, on the UI thread where
                    // it would show. P5-FX-010: the queue shows the
                    // message; P6-V26 (finding 026 part b): a too-large
                    // send offers the Tools card.
                    let send_vm = self.send_vm.clone();
                    let current = send_vm
                        .as_ref()
                        .map(|s| s.lock().unwrap_or_else(|p| p.into_inner()).send_epoch());
                    if current.is_none_or(|c| c == epoch) {
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message,
                            sticky: false,
                        });
                        if too_large && let Some(send_vm) = send_vm {
                            send_vm
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .set_too_many_coins();
                            self.sync_send_form();
                        }
                    }
                }
                VmResult::HeldSends(held) => {
                    self.sections.home.dirty = true;
                    self.home.set_held_sends(held);
                }
                VmResult::HeldSendsAnswered(res) => {
                    self.sections.home.dirty = true;
                    self.home.set_held_answer(None);
                    match res {
                        Ok(()) => self.home.set_held_sends(None),
                        // The card stays: the user can answer again.
                        Err(_) => self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr(home::HELD_SENDS_NOT_SAVED).into_owned(),
                            sticky: false,
                        }),
                    }
                }
                VmResult::HomeHistory(rows) => {
                    self.sections.home.dirty = true;
                    // The Home seed page landed (P5-FX-012 item 1): upsert
                    // its rows into the Home VM (dedupe by txid; the
                    // `TxChanged` flushes keep upserting from then on).
                    for row in &rows {
                        self.home.apply_tx(row);
                    }
                    self.sync_home();
                }
                VmResult::FiatPrice { epoch, reply } => {
                    // P6-X39: a lookup that went out before the price
                    // settings changed answers for the old currency.
                    if epoch != self.price_epoch {
                        continue;
                    }
                    self.sections.home.dirty = true;
                    // The price landed (P5-FX-012 item 2; P6-X39): toggle
                    // off hides both fiat lines (PLAN §6.10); on without a
                    // price, Home shows `≈ —` (the next try comes after
                    // PRICE_RETRY) and the Send form leaves Fiat mode,
                    // clearing a typed fiat amount (review C1); a price
                    // feeds the Home line and the Send form's Fiat mode
                    // alike (in Fiat mode the form converts the typed
                    // number to sats with it — never display only). A
                    // setting that could not be read (review C4) shows no
                    // line and is tried again after PRICE_RETRY.
                    self.price_failed = !reply.known || (reply.lookups_on && reply.price.is_none());
                    if reply.known {
                        let shown = self.home_price(&reply);
                        self.home.set_fiat_reply(reply.lookups_on, shown);
                    } else {
                        self.home.set_fiat_unknown();
                    }
                    if let Some(send_vm) = self.send_vm.clone() {
                        send_vm
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .apply_price(reply.price);
                        self.sync_send_form();
                    }
                    self.sync_home();
                }
            }
        }
        // P5-FX-014 (Fable 014): the check_words debounce's trailing edge —
        // a keystroke inside the 150 ms window skipped its check; retry it
        // now (the 200 ms production tick is always past the window; the
        // test pumps keep going until it lands).
        if self.words_check_throttled {
            self.words_check_throttled = false;
            self.fire_check();
        }
        // Fable 020 item 2 (P5-FX-020b): the activity search debounce's
        // trailing edge — a keystroke inside the 200 ms window parked its
        // text in the VM and skipped its query; the window is now open, so
        // commit the FINAL typed text (at most one query per window, the
        // P5-FX-014 check_words shape).
        if self.activity.commit_pending_label() {
            self.sections.activity.dirty = true;
            let plan = self.activity.first_page_plan();
            for ctx in plan {
                self.issue_history(ctx, None);
            }
            if self.route() == Screen::Activity {
                self.sync_activity();
            }
        }
        if any {
            self.sync_all();
        }
        any
    }

    /// An activity row was tapped (P5-B1-3): open the tx's detail — the load
    /// is issued on the command thread and the result lands through
    /// [`VmResult::TxDetail`] → [`Self::apply_tx_detail`]. A malformed hex
    /// (should not happen — the rows carry the VM's own display strings)
    /// simply does not navigate.
    pub fn open_tx_detail(&mut self, txid_hex: String) {
        self.note_activity();
        let Ok(txid) = Txid::from_display_hex(&txid_hex) else {
            return;
        };
        self.load_tx_detail(txid);
        // P6-X76b: the shown tx's future badge.
        self.issue_future_badges();
        self.router.navigate(Screen::TxDetail);
        self.sync_all();
    }

    /// Issue the `Core::tx_detail` fetch; the VM shows its loading state
    /// until the result lands. A `None` handle (node-less UI tests) issues
    /// nothing — those tests feed [`Self::apply_tx_detail`] directly.
    fn load_tx_detail(&mut self, txid: Txid) {
        self.tx_detail.open(txid);
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.tx_detail(txid)),
            move |res| {
                // P6-X24: a ledger error (now typed, was a lane panic)
                // reads as any other failed fetch here: "not found".
                let _ = tx.send(VmResult::TxDetail {
                    detail: res.and_then(|r| r).ok().flatten(),
                });
            },
        );
    }

    /// The `Core::tx_detail` result landed (the `VmResult::TxDetail` path;
    /// the node-less UI tests call this directly as their feed): apply it to
    /// the VM — `None` = unknown txid → "not found".
    pub fn apply_tx_detail(&mut self, detail: Option<TxDetail>) {
        // P6-V35 (Fable 059 item 5): the by-id re-read (a label save's) also
        // refreshes that transaction's loaded activity rows, wherever they
        // sit — the page-one re-read missed rows past the newest 200.
        if let Some(d) = &detail {
            self.activity.refresh_tx(&d.summary);
        }
        // P6-X132: a row menu's Edit label / View in explorer was chosen just
        // before this load — it fires once the detail is here (a "not found"
        // drops it: there is no detail to act on).
        let landed = detail.is_some();
        self.tx_detail.apply(detail);
        if landed {
            if let Some(t) = self.row_menu_edit_label_pending.take()
                && self.tx_detail.txid() == Some(t)
            {
                self.on_tx_label_edit_requested();
            }
            if let Some(t) = self.row_menu_explorer_pending.take()
                && self.tx_detail.txid() == Some(t)
            {
                self.on_explorer_link(None);
            }
        } else {
            self.row_menu_edit_label_pending = None;
            self.row_menu_explorer_pending = None;
        }
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
    }

    /// P6-V13 (finding 019): an explorer link on the tx detail was clicked —
    /// the txid (`None`) or an address (its display string, resolved to the
    /// typed address of the shown tx). The first click ever shows the
    /// one-time notice; later clicks open the browser.
    pub fn on_explorer_link(&mut self, address: Option<String>) {
        self.note_activity();
        let target = match address {
            None => self.tx_detail.explorer_tx(),
            Some(a) => self
                .tx_detail
                .explorer_address(&a)
                .map(tx_detail::ExplorerTarget::Address),
        };
        let outcome = self.tx_detail.request_explorer(target);
        self.explorer_outcome(outcome);
    }

    /// The notice's Open (`true`: persist "seen", then open) or Cancel.
    pub fn on_explorer_notice(&mut self, open: bool) {
        self.note_activity();
        if !open {
            self.tx_detail.cancel_notice();
            self.sync_tx_detail();
            return;
        }
        let outcome = self.tx_detail.confirm_notice();
        if self.tx_detail.explorer_notice_seen()
            && let Err(e) = self.settings.set_explorer_notice_seen()
        {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.explorer_outcome(outcome);
    }

    /// Apply an explorer click's outcome: a launch failure toasts (the link
    /// never dies silently); the notice state syncs.
    fn explorer_outcome(&mut self, outcome: tx_detail::ExplorerOutcome) {
        if let tx_detail::ExplorerOutcome::Failed(e) = outcome {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_args("Could not open the explorer: {}", &[&e.to_string()]),
                sticky: false,
            });
        }
        self.sync_tx_detail();
    }

    /// Test seam (finding 019): replace the browser launcher, so UI tests
    /// record the command instead of starting a browser.
    pub fn set_browser_opener(&mut self, opener: Box<tx_detail::BrowserOpener>) {
        self.tx_detail.set_opener(opener);
    }

    /// P6-X89: the About screen's twin of `set_browser_opener`: replace the
    /// About links' launcher so UI tests record the command instead of
    /// starting a browser.
    pub fn set_about_opener(&mut self, opener: Box<tx_detail::BrowserOpener>) {
        self.about_opener = opener;
    }

    /// The gui.toml settings the screens read (set by `main` from the loaded
    /// config): the wallet's chain (address display + explorer base) and
    /// whether the tx detail shows explorer links (default on, finding 019).
    pub fn set_gui_settings(&mut self, network: Chain, explorer_links: bool) {
        self.tx_detail.set_network(network);
        self.tx_detail.set_explorer_links(explorer_links);
        // P6-V46: the export's address column uses the same display form.
        self.set_export_network(network);
        // Receive (P5-B2-1): the address display form follows the wallet chain.
        self.receive.set_network(network);
        // Tools (P6-V26): the destination rows use the same display form.
        self.tools.set_network(network);
        // Address book (P5-B2-2): its rows and form use the same display form.
        self.address_book.set_network(network);
        // The assets send form (P5-A4-1b): address validation runs against
        // the chain's params.
        self.assets.set_chain(network);
        // P6-AS9a: the create-asset form parses its outside address against
        // the same params.
        self.asset_create.set_network(network);
        // The import screen (P5-FX-021): the xpub placeholder names the chain's
        // BIP44 path (mainnet 200', regtest 1').
        self.onboarding_import.set_chain(network);
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
        if self.route() == Screen::Receive {
            self.sync_receive();
        }
        if self.route() == Screen::AddressBook {
            self.sync_address_book();
        }
        if self.route() == Screen::AssetCreate {
            self.sync_asset_create();
        }
    }

    /// P6-F006 item 5: whether auto-lock should fire this tick, from the two
    /// idle readings — `mono` (the monotonic clock, which pauses while the
    /// machine suspends on Linux) and `wall` (the wall clock, which advances
    /// through suspend). Either reaching `limit` means the wallet has been
    /// idle long enough: the monotonic reading covers normal idle time, the
    /// wall reading catches a machine that slept past the limit while the
    /// monotonic one barely moved. `wall` is `ZERO` when the wall clock went
    /// backwards (NTP), so the monotonic reading alone still governs.
    #[must_use]
    fn auto_lock_due(mono: Duration, wall: Duration, limit: Duration) -> bool {
        mono.max(wall) >= limit
    }

    /// P6-F006 item 1: tighten `<data_dir>/gui.toml` to owner-only `0600`
    /// (fix-on-load — whatever is on disk now gets fixed when the config is
    /// handed to the VM). Best-effort: a permission failure is ignored.
    /// Unix only; on Windows `%APPDATA%` is per-user already.
    #[cfg(unix)]
    fn tighten_gui_toml(data_dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let path = data_dir.join("gui.toml");
        if path.is_file() {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }

    /// One auto-lock tick (every `Theme.m-normal` = 200 ms): drain results,
    /// then, when the wallet is unlocked and idle past the limit, fire
    /// `Core::lock` (decision 3). A zero `auto_lock` disables the feature.
    pub fn on_auto_lock_tick(&mut self) {
        self.on_auto_lock_tick_at(Instant::now(), SystemTime::now());
    }

    /// P6-V19a: how long the machine slept between two ticks, from the two
    /// clocks' gaps since the last tick (finding 011 "The timer": "on resume
    /// after any gap over 60 s, lock"). Linux and macOS: `Instant` stops
    /// while the machine sleeps and the wall clock does not, so the sleep is
    /// the wall gap minus the monotonic one — a long stall of the UI thread
    /// (or a test that runs no ticks) is not a sleep. Windows: `Instant`
    /// (QueryPerformanceCounter) runs on through sleep, so a tick gap itself
    /// is the sign; the 200 ms tick never stalls that long while the app
    /// runs.
    #[must_use]
    pub fn slept_between_ticks(mono_gap: Duration, wall_gap: Duration) -> Duration {
        let stopped_clock = wall_gap.saturating_sub(mono_gap);
        if cfg!(windows) {
            stopped_clock.max(mono_gap)
        } else {
            stopped_clock
        }
    }

    /// [`Self::on_auto_lock_tick`] at the given clock readings (P6-V19a: the
    /// clock seam the resume test drives with chosen instants, like
    /// [`Self::on_words_tick`]). Besides the idle limit, a sleep between two
    /// ticks over [`RESUME_LOCK_GAP`] locks an unlocked wallet at once.
    pub fn on_auto_lock_tick_at(&mut self, now: Instant, now_wall: SystemTime) {
        let mono_gap = now.saturating_duration_since(self.last_tick);
        let wall_gap = now_wall
            .duration_since(self.last_tick_wall)
            .unwrap_or(Duration::ZERO);
        self.last_tick = now;
        self.last_tick_wall = now_wall;
        let _ = self.pump_results();
        self.sync_first_scan();
        // Home's relative times re-format when the minute changes (P5-FX-012
        // item 4): the 200 ms tick would otherwise rewrite the subtitles
        // five times a second — `tick_times` fires once per minute. Before
        // the auto-lock guard on purpose: the times refresh even with
        // auto-lock disabled.
        // P6-X37 item 7: the rows read "Today - 3:42 PM", so the minute
        // check also rolls "Today" into "Yesterday" at local midnight — on
        // Home and, while it is shown, on Activity (its one model is
        // mutated in place; a hidden Activity is rewritten when entered).
        // P6-X110: the sync bar's gates and its time left; nothing to do
        // while it is hidden.
        if self.home.bar().active() {
            self.home.set_scan_state(rl_core::spv::spv_scan_state());
            let ctx = self.scan_context();
            self.home.bar_update(&ctx);
            if self.route() == Screen::Home {
                home::write_sync_lines(&self.app, &self.home);
            }
        }
        // P6-X118: the header download's time left, on its screen (a stall
        // takes it back to an estimate).
        match self.route() {
            Screen::OnboardingRestore => self
                .app
                .global::<OnboardingRestoreGlobal>()
                .set_eta_line(self.onboarding_restore.eta_line().into()),
            Screen::OnboardingImport => self
                .app
                .global::<OnboardingImportGlobal>()
                .set_eta_line(self.onboarding_import.eta_line().into()),
            _ => {}
        }
        if self.home.tick_times(home::unix_now()) {
            self.sync_home();
            if self.route() == Screen::Activity {
                self.sync_activity();
            }
            // P6-X144: the Assets page's "Recent activity" rows carry
            // relative times too — re-form them on the tick (the page's
            // held assets themselves are event-driven; this is the time
            // formatting only).
            if self.route() == Screen::Assets {
                self.sync_assets();
            }
            // P6-X76b: a shown future's time left on the detail moves too
            // (its clock ticks; nothing else on the screen does).
            if self.route() == Screen::TxDetail && self.tx_detail.shows_future() {
                self.sync_tx_detail();
            }
        }
        // P6-AS10: the scan's state has no event of its own — the asset
        // page's Mint follows it on the tick (P6-AS9b: only this answer is
        // read; the page is written when it changed).
        if self.route() == Screen::AssetDetail {
            let synced = self.mint_synced();
            if self.assets.set_synced(synced) {
                assets::sync_detail_to_global(&self.app, &mut self.assets);
            }
        }
        // P6-X76b: a badge read a wallet change asked for inside the gap —
        // served once the gap has passed.
        self.serve_due_badges();
        // P6-V14 (finding 020): the shown words — hidden when the window
        // is no longer in front, else the 5:00 clock runs. Before the
        // auto-lock guard on purpose: both run with auto-lock off too.
        if self.security.has_words() {
            let in_front = self.window_in_front();
            self.on_window_front_changed(in_front);
            // P6-X68 ("Hides in 5:01"): a reveal can land in the pump just
            // above, and its deadline is set from the real clock AT the
            // apply. Counting it from this tick's `now` — read BEFORE the
            // pump — shows "Hides in 5:01" on the first ticks, so the
            // clock is re-read after the pump.
            self.on_words_tick(Instant::now());
        }
        // P6-V19a: the lock screen's wait counts down (before the guards:
        // the wallet is locked while it runs).
        self.on_lock_tick(now);
        // P6-V19c: the Security page's code wait counts down too.
        self.on_security_tick(now);
        // P6-V21: the setup page's 5-minute close and the two waits.
        self.on_second_factor_tick_at(now, now_wall);
        // P6-V26: the Tools card's debounced plan, its run's status poll
        // (also while locked — a lock never stops a run) and countdown.
        self.tools_tick();
        // P6-V19b: the lock tooltip and the sheet row count down once a
        // second (only while one of them shows).
        self.spend_tick(now, now_wall);
        // P6-V26b: the backup section's code wait counts down.
        self.backup_tick(now);
        // P6-V46: `KitToday` (the date pickers' upper bound) rolls at local
        // midnight.
        self.export_tick(now_wall);
        if self.auto_lock.is_zero() || !self.lock.is_unlocked() {
            return;
        }
        if self.router.current() == Screen::Lock {
            return;
        }
        // P6-F006 item 5: two idle readings. The monotonic elapsed pauses
        // during suspend on Linux; the wall-clock elapsed does not. Lock if
        // EITHER has reached the limit — the wall reading is what catches a
        // machine that was suspended past the limit.
        let mono = now.saturating_duration_since(self.last_activity);
        let wall = now_wall
            .duration_since(self.last_activity_wall)
            .unwrap_or(Duration::ZERO);
        // P6-V19a (finding 011): a sleep or hibernation of more than a
        // minute locks at once, even with an hour's idle limit.
        let slept = Self::slept_between_ticks(mono_gap, wall_gap);
        if Self::auto_lock_due(mono, wall, self.auto_lock) || slept > RESUME_LOCK_GAP {
            self.request_core_lock();
        }
    }

    /// P6-V19a: one lock-screen clock tick at `now` — the wait (Core's code
    /// wait, or the delay after five wrong passwords) counts down once a
    /// second and Unlock comes back at zero. Public as the clock seam for
    /// tests (like [`Self::on_words_tick`]).
    pub fn on_lock_tick(&mut self, now: Instant) {
        if self.lock.tick(now) {
            self.sections.lock.dirty = true;
            self.sync_all();
        }
    }

    /// Fire `Core::lock`; the `VmResult::Lock` it posts shows the lock screen
    /// (`apply_lock` + `show_lock`). ONE path for the idle timer and the top
    /// strip's lock button (P6-V10, finding 011 card 1): `Core::lock` drops
    /// and zeroizes the secrets and the keychain either way.
    fn request_core_lock(&mut self) {
        self.core_lock_requests += 1;
        self.note_activity(); // the lock screen counts as activity
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.lock()),
                    move |res| {
                        // Lock the UI only if the Core locked; a failed
                        // lock must not show the lock screen.
                        if res.is_ok() {
                            let _ = tx.send(VmResult::Lock);
                        }
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::Lock);
            }
        }
    }

    /// The top strip shows on this route (P6-V10, finding 016): every route
    /// but the lock screen and onboarding (app.slint's `strip-shown`).
    fn strip_route(s: Screen) -> bool {
        !matches!(
            s,
            Screen::Lock
                | Screen::OnboardingCreate
                | Screen::OnboardingRestore
                | Screen::OnboardingImport
                | Screen::OnboardingServices
                | Screen::OnboardingWelcome
                | Screen::LockReset
                | Screen::OnboardingRestoreBackup
        )
    }

    /// The top strip's Home button (P6-V10, finding 016): the rail's Home
    /// pick — the stack resets to `[Home]`, so Back never returns into a
    /// half-filled form (the Send form keeps its text behind it, as with
    /// Back). On a review sheet the draft is cancelled FIRST, through the
    /// same path as Cancel/Escape, so no draft stays open behind Home. A
    /// no-op where the strip is hidden (the lock screen, onboarding).
    pub fn home_pressed(&mut self) {
        let cur = self.router.current();
        if !Self::strip_route(cur) {
            return;
        }
        if matches!(cur, Screen::SendReview | Screen::SendReviewFuture) {
            self.send_sheet_cancelled();
        }
        self.nav_to(Screen::Home);
    }

    /// The top strip's lock button (P6-V10, finding 011 card 1). Unlocked:
    /// lock at once (no confirm: locking is always safe) through the idle
    /// timer's path (`request_core_lock`). Locked (the strip is hidden
    /// on the lock screen, so only if the VM is locked elsewhere, as in a
    /// node-less test): bring the lock screen up, focus in its password box.
    pub fn lock_pressed(&mut self) {
        if !self.lock.is_unlocked() {
            self.show_lock();
            return;
        }
        if self.router.current() == Screen::Lock {
            return;
        }
        self.request_core_lock();
    }

    /// What Core does beside the sync lines (its slots; the seam's in a test).
    fn scan_context(&self) -> onboarding_restore::ScanContext {
        self.scan_context
            .clone()
            .unwrap_or_else(onboarding_restore::ScanContext::read)
    }

    /// Test seam: what Core does beside the sync lines (`None` = its slots).
    pub fn set_scan_context(&mut self, ctx: Option<onboarding_restore::ScanContext>) {
        self.scan_context = ctx;
    }

    /// P6-X118: the first-scan screen that just ended fell back to the P2P
    /// scan: its one plain line goes on as a note (the screen often ends
    /// right after the line appears), and Core's own warning, which may
    /// still be on its way, is not shown on top of it.
    fn tell_fallback(&mut self, line: &'static str) {
        self.fallback_told = !line.is_empty();
        if !line.is_empty() {
            self.push_toast(Toast {
                kind: ToastKind::Warning,
                message: crate::i18n::tr_dyn(line),
                sticky: false,
            });
        }
    }

    /// P6-X118: the scan notice's OK (or Escape).
    pub fn close_scan_notice(&mut self) {
        self.note_activity();
        self.home.close_scan_notice();
        self.sync_home();
    }

    /// P6-X63b: a first-scan screen (restore or import) is showing its
    /// progress step — where the P2P fallback line takes the place of the
    /// Electrum warning toast.
    fn first_scan_on_screen(&self) -> bool {
        self.onboarding_restore.step() == onboarding_restore::Step::Restoring
            || self.onboarding_import.step() == onboarding_import::Step::Importing
    }

    /// The current route (for tests and shots).
    #[must_use]
    pub fn route(&self) -> Screen {
        self.router.current()
    }

    /// The wallet is unlocked (auto-lock only watches unlocked wallets).
    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.lock.is_unlocked()
    }

    /// A `Core::unlock` attempt is running (the Unlock button stays disabled).
    #[must_use]
    pub fn unlock_in_flight(&self) -> bool {
        self.lock.unlock_in_flight()
    }

    /// P6-V19a: the lock screen's code box shows (Core's hint or answer).
    #[must_use]
    pub fn lock_code_shown(&self) -> bool {
        self.lock.code_shown()
    }

    /// P6-V19a: seconds left in the lock screen's wait (0 = Unlock works).
    #[must_use]
    pub fn lock_wait_secs(&self) -> u64 {
        self.lock.wait_secs()
    }

    /// The onboarding create VM (P5-A2-1; the UI test asserts its state and
    /// Debug redaction through this).
    #[must_use]
    pub fn onboarding_create(&self) -> &onboarding_create::OnboardingCreateVm {
        &self.onboarding_create
    }

    /// The onboarding create VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn onboarding_create_mut(&mut self) -> &mut onboarding_create::OnboardingCreateVm {
        &mut self.onboarding_create
    }

    /// The activity VM (P6-V01: the search test reads the committed filter).
    #[must_use]
    pub fn activity(&self) -> &activity::ActivityVm {
        &self.activity
    }

    /// The receive VM (P6-V11: the real-Core list test waits on its state).
    #[must_use]
    pub fn receive(&self) -> &receive::ReceiveVm {
        &self.receive
    }

    /// The security screen VM (P5-B3-2; the UI test asserts its state — the
    /// words are redacted from its Debug).
    #[must_use]
    pub fn security(&self) -> &settings_security::SettingsSecurityVm {
        &self.security
    }

    /// The security screen VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn security_mut(&mut self) -> &mut settings_security::SettingsSecurityVm {
        &mut self.security
    }

    /// The About screen VM (P5-B3-2; the UI test asserts its state).
    #[must_use]
    pub fn about(&self) -> &about::AboutVm {
        &self.about
    }

    /// The About screen VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn about_mut(&mut self) -> &mut about::AboutVm {
        &mut self.about
    }

    /// The onboarding restore VM (P5-A2-2; the UI test asserts its state and
    /// Debug redaction through this).
    #[must_use]
    pub fn onboarding_restore(&self) -> &onboarding_restore::OnboardingRestoreVm {
        &self.onboarding_restore
    }

    /// The onboarding restore VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn onboarding_restore_mut(&mut self) -> &mut onboarding_restore::OnboardingRestoreVm {
        &mut self.onboarding_restore
    }

    /// The onboarding import VM (P5-A2-3; the UI test asserts its state and
    /// Debug redaction through this).
    #[must_use]
    pub fn onboarding_import(&self) -> &onboarding_import::OnboardingImportVm {
        &self.onboarding_import
    }

    /// The onboarding import VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn onboarding_import_mut(&mut self) -> &mut onboarding_import::OnboardingImportVm {
        &mut self.onboarding_import
    }

    /// The onboarding services VM (P5-A2-3; the UI test asserts its state
    /// through this).
    #[must_use]
    pub fn onboarding_services(&self) -> &onboarding_services::OnboardingServicesVm {
        &self.onboarding_services
    }

    /// The settings screen's VM (the services-section UI test, P5-B3-1b,
    /// asserts its shared services VM through this).
    #[must_use]
    pub fn settings(&self) -> &settings::SettingsVm {
        &self.settings
    }

    /// The Home screen's VM (P5-FX-003: the restart test asserts the new
    /// `Core`'s snapshot landed in the VM through this — the `sync` line
    /// the pill renders is exactly what the pump flushed last).
    #[must_use]
    pub fn home(&self) -> &home::HomeVm {
        &self.home
    }

    /// The home VM, mutable (Fable 020 item 4; P5-FX-020d): the sync pill
    /// reads its ONE `paused_scan` flag — set by a cancel that kept the
    /// wallet — into the pill's `"Scan paused"` state, the same flag that
    /// raises Home's banner; the node-less UI tests drive it directly (a
    /// real pause arrives through [`Self::converge_on_paused_wallet`]).
    #[must_use]
    pub fn home_mut(&mut self) -> &mut home::HomeVm {
        &mut self.home
    }

    /// The onboarding services VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn onboarding_services_mut(&mut self) -> &mut onboarding_services::OnboardingServicesVm {
        &mut self.onboarding_services
    }

    // ── Activity screen (P5-B1-2, PLAN §7.2) ──────────────────────────────────

    /// The screen was entered: make sure its current view gets its first
    /// page(s), fetch the futures/assets aux (the countdowns + the Assets
    /// filter) and sync. Idempotent — a re-entry with a loaded view only
    /// refreshes the aux (local wallet queries, never network). The past days
    /// move with the calendar, so their dates are read again.
    pub fn enter_activity(&mut self) {
        self.apply_activity_dates(self.activity.dates());
        self.activity.enter();
        self.issue_aux();
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        // P6-X48-d2 review C1: an asset whose first page failed while another
        // asset has rows is asked again here; the list would ask only at its
        // end, which a short list never reaches.
        for ctx in self.activity.unloaded_asset_plan() {
            self.issue_history(ctx, None);
        }
        self.sync_activity();
    }

    /// The screen's `filter-selected` callback (chip index 0–2): switch the
    /// view, re-plan its first page and sync.
    pub fn on_activity_filter(&mut self, d: i32) {
        self.note_activity();
        self.activity.set_filter(activity::Filter::from_ui(d));
        self.ask_first_pages();
    }

    /// The screen's `kind-toggled` callback (P6-X142: 0 RTM, 1 Futures, 2
    /// Assets): a refused one (the last switch) is written back as it was.
    pub fn on_activity_kind(&mut self, i: i32, on: bool) {
        self.note_activity();
        let kind = match i {
            1 => TxKind::Future,
            2 => TxKind::Asset,
            _ => TxKind::Rtm,
        };
        self.activity.set_kind(kind, on);
        self.ask_first_pages();
    }

    /// The date drop-down or its wheels changed (P6-X142).
    pub fn on_activity_dates(&mut self, dates: activity::Dates) {
        self.note_activity();
        self.apply_activity_dates(dates);
        self.ask_first_pages();
    }

    /// The choice as seconds in the zone times show in, as of now.
    fn apply_activity_dates(&mut self, dates: activity::Dates) {
        let range = dates.range(&*self.export_zone(), home::unix_now());
        self.activity.set_dates(dates, range);
    }

    /// A row of the dates list was picked (P6-X143).
    pub fn on_activity_dates_picked(&mut self, index: i32) {
        self.on_activity_dates(self.activity.picked_dates(index));
    }

    /// A custom day button (P6-X143): the wheels' card opens on its side.
    pub fn on_activity_day(&mut self, side: i32, keyboard: bool) {
        self.note_activity();
        self.open_activity_date_picker(side, keyboard);
    }

    /// The ✕ beside a custom day (P6-X143): the side is open again, as in
    /// the export sheet.
    pub fn on_activity_day_cleared(&mut self, side: i32) {
        let activity::Dates::Custom { mut from, mut to } = self.activity.dates() else {
            return;
        };
        match side {
            1 => from = None,
            2 => to = None,
            _ => return,
        }
        self.on_activity_dates(activity::Dates::Custom { from, to });
    }

    /// Open the wheels' card on one side (1 = From, 2 = To): the wheels start
    /// where the side stands — From at its day, else the oldest loaded row,
    /// else the genesis; To at its day, else today — clamped to the export's
    /// bounds (the genesis to today).
    fn open_activity_date_picker(&mut self, side: i32, keyboard: bool) {
        if !(1..=2).contains(&side)
            || !matches!(self.activity.dates(), activity::Dates::Custom { .. })
        {
            return;
        }
        let now = home::unix_now();
        let zone = self.export_zone();
        let today = zone.local_day(now);
        let (from, to) = match self.activity.dates() {
            activity::Dates::Custom { from, to } => (from, to),
            _ => (None, None),
        };
        let day = match side {
            1 => from
                .or_else(|| self.activity.oldest_timestamp().map(|t| zone.local_day(t)))
                .unwrap_or(date_pick::GENESIS_DAY),
            _ => to.unwrap_or(today),
        }
        .clamp_to(date_pick::GENESIS_DAY, today.max(date_pick::GENESIS_DAY));
        let g = self.app.global::<ActivityGlobal>();
        g.set_pick_year(day.year);
        g.set_pick_month(day.month);
        g.set_pick_day(day.day);
        self.activity.set_picking(u8::try_from(side).unwrap_or(1));
        self.activity.set_date_focus_key(keyboard);
        self.sync_activity();
    }

    /// Done on the wheels' card (P6-X143): the side takes the rolled day; a
    /// day past the other's makes the other take the same one (both then
    /// show it), and the choice narrows to the pair.
    pub fn on_activity_day_done(&mut self, side: i32) {
        self.note_activity();
        if self.activity.picking() != u8::try_from(side).unwrap_or(0) {
            return;
        }
        let zone = self.export_zone();
        let today = zone.local_day(home::unix_now());
        let g = self.app.global::<ActivityGlobal>();
        let day = date_pick::Ymd {
            year: g.get_pick_year(),
            month: g.get_pick_month(),
            day: g.get_pick_day(),
        }
        .clamp_to(date_pick::GENESIS_DAY, today.max(date_pick::GENESIS_DAY));
        let (mut from, mut to) = match self.activity.dates() {
            activity::Dates::Custom { from, to } => (from, to),
            _ => (None, None),
        };
        match side {
            1 => {
                from = Some(day);
                if to.is_some_and(|t| day > t) {
                    to = Some(day);
                }
            }
            _ => {
                to = Some(day);
                if from.is_some_and(|f| day < f) {
                    from = Some(day);
                }
            }
        }
        self.activity.set_picking(0);
        self.activity.set_date_focus_key(false);
        self.apply_activity_dates(activity::Dates::Custom { from, to });
        self.ask_first_pages();
    }

    /// Cancel on the wheels' card (its buttons, the backdrop, Escape): it
    /// closes without a change.
    pub fn on_activity_day_cancelled(&mut self) {
        self.note_activity();
        if self.activity.picking() != 0 {
            self.activity.set_picking(0);
            self.activity.set_date_focus_key(false);
            self.sync_activity();
        }
    }

    /// Escape on the Activity screen (P6-X143): an open wheels' card closes
    /// first (like the export sheet's picker view).
    fn activity_escape(&mut self) -> bool {
        if self.router.current() == Screen::Activity && self.activity.picking() != 0 {
            self.on_activity_day_cancelled();
            true
        } else {
            false
        }
    }

    /// "See all" on the Futures or Assets page (P6-X142): Activity with only
    /// that kind.
    pub fn show_activity_of(&mut self, kind: TxKind) {
        self.note_activity();
        self.activity.show_only(kind);
        self.app
            .global::<crate::Activity>()
            .set_label_query(Default::default());
        self.nav_to(Screen::Activity);
    }

    /// Ask the current view's first page(s), if it needs them, and sync.
    fn ask_first_pages(&mut self) {
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        self.sync_activity();
    }

    /// The screen's `label-changed` callback (the search text; "" clears back
    /// to the chip filter). Debounced (Fable 020 item 2): a keystroke inside
    /// the 200 ms window parks in the VM and skips its query (the view keeps
    /// the last committed text until the trailing edge commits the FINAL
    /// text — [`Self::pump_results`]); the sync still runs for the chips'
    /// "search active" state (P6-V01: it never writes the text back).
    pub fn on_activity_label(&mut self, q: String) {
        self.note_activity();
        if self.activity.set_label(q) {
            let plan = self.activity.first_page_plan();
            for ctx in plan {
                self.issue_history(ctx, None);
            }
        }
        self.sync_activity();
    }

    /// The screen's `load-more-requested` callback (scrolled to the end):
    /// issue the next page for every view whose last page was full, each
    /// carrying its keyset `before` cursor (Fable 020 item 3) — the server
    /// skips exactly what is already shown.
    ///
    /// P6-X46: not a user action by itself. The list also asks when it comes
    /// to rest near its end with no input (a page landed, the window grew),
    /// so the idle clock is NOT reset here: a wheel or drag scroll stamps it
    /// in the list's `scrolled()` handler and a key press in the window's
    /// key hook.
    pub fn on_activity_load_more(&mut self) {
        let plan = self.activity.next_page_plan();
        for (ctx, before) in plan {
            self.issue_history(ctx, before);
        }
        self.sync_activity();
    }

    /// Apply one history page of the CURRENT question (the node-less UI
    /// tests' page feed) — [`Self::apply_activity_page_at`] at the current
    /// generation.
    pub fn apply_activity_page(&mut self, asset_id: Option<String>, rows: &[TxSummary]) {
        let generation = self.activity.generation();
        self.apply_activity_page_at(generation, asset_id, rows);
    }

    /// Apply one history page (the `VmResult::ActivityPage` path): the asset
    /// context by id (the VM keeps the display names; a short id covers an
    /// asset that left the held list mid-flight), dedupe against the loaded
    /// rows and sync while the screen is shown. P6-V35 (Fable 059): `generation` is
    /// the generation the request was issued under — an answer to an older
    /// question (the chip or search changed meanwhile) is dropped.
    pub fn apply_activity_page_at(
        &mut self,
        generation: u64,
        asset_id: Option<String>,
        rows: &[TxSummary],
    ) {
        let ctx = match asset_id {
            Some(id) => Some(
                self.activity
                    .assets()
                    .iter()
                    .find(|a| a.asset_id == id)
                    .cloned()
                    .unwrap_or_else(|| activity::AssetRef::of_id(&id)),
            ),
            None => None,
        };
        if self.activity.apply_page_at(generation, ctx, rows) && self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// One history page failed (the `VmResult::ActivityPageError` path,
    /// P6-X48). The user sees the one activity toast; the page's in-flight
    /// count comes off, so "Loading older activity…" clears and the list is
    /// not stuck; and that view pauses paging until the screen is entered
    /// again or the question changes (the list's resting-at-the-end trigger,
    /// P6-X46, would otherwise ask again at once, error after error). A
    /// failure under an older question is dropped silently, like its page.
    pub fn apply_activity_page_error(&mut self, generation: u64, asset_id: Option<String>) {
        if !self
            .activity
            .page_failed_at(generation, asset_id.as_deref())
        {
            return;
        }
        self.push_toast(activity_error_toast());
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// The node-less UI tests' stand-in for [`Self::issue_history`]'s
    /// in-flight count (P6-X48): with no `Core` to ask, the test marks the
    /// page it is about to answer as in flight, and the screen shows
    /// "Loading older activity…" exactly as for a real request.
    #[doc(hidden)]
    pub fn note_activity_page_in_flight(&mut self) {
        self.activity.note_outgoing();
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// Apply the activity aux result (`VmResult::ActivityAux`; the node-less
    /// tests call this directly as their seed): the futures locks + held
    /// assets, and — if the Assets view is waiting for its list — plan the
    /// per-asset pages now.
    pub fn apply_aux(&mut self, futures: Vec<FutureLock>, assets: Vec<AssetBalance>) {
        // P6-X76b: the same locks feed every screen's future badges.
        self.store_future_locks(futures);
        // P6-AS8: the same held assets feed the detail screen's kind line.
        self.tx_detail.set_assets(assets.clone());
        self.activity.set_assets(assets);
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// Issue one history page on the command thread; the result lands
    /// through [`VmResult::ActivityPage`]. The query is the VM's own for this
    /// view (Fable 020 items 1–3): the chip's `direction` / `futures_only`,
    /// the committed label, and the keyset `before` cursor (`None` = first
    /// page) — built by [`activity::ActivityVm::page_query`]. A `None` handle
    /// (node-less UI tests) issues nothing — those tests seed rows through
    /// [`Self::handle_flush`] / [`Self::apply_aux`].
    fn issue_history(
        &mut self,
        ctx: Option<activity::AssetRef>,
        before: Option<activity::PageCursor>,
    ) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let query = self.activity.page_query(&ctx, before);
        let generation = self.activity.generation();
        let asset_id = ctx.map(|a| a.asset_id);
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.history(query)),
            move |res| match res {
                Ok(rows) => {
                    let _ = tx.send(VmResult::ActivityPage {
                        generation,
                        asset_id,
                        rows,
                    });
                }
                Err(_) => {
                    // P6-X48: tagged like its page, so the count comes off.
                    let _ = tx.send(VmResult::ActivityPageError {
                        generation,
                        asset_id,
                    });
                }
            },
        );
        self.activity.note_outgoing();
    }

    /// Issue the label re-read (P5-FX-018): after a successful `set_label`,
    /// re-fetch the first page of every view that currently has loaded rows,
    /// with that view's current query — a label write emits no event, and
    /// Core resolves a row's label from its outputs, so loaded rows refresh
    /// only from a read. The pages land through
    /// [`VmResult::ActivityLabelRefresh`] (in place — no pagination
    /// bookkeeping, no outgoing note: the activity screen is not even
    /// shown). A failed re-read is silent: the rows keep their last known
    /// labels (the write itself succeeded; the next activity entry re-reads).
    /// A `None` handle (node-less UI tests) issues nothing — those tests
    /// drive [`Self::apply_activity_label_refresh`] directly.
    fn issue_history_refresh(&mut self) {
        let plan = self.activity.views_with_rows();
        for ctx in plan {
            let Some(h) = self.handle.clone() else {
                return;
            };
            // The view's own query (Fable 020 items 1–3): first page
            // (`before: None`), so the refresh re-reads what is shown.
            let query = self.activity.page_query(&ctx, None);
            let asset_id = ctx.map(|a| a.asset_id);
            let tx = self.results_tx.clone();
            h.call(
                move |core, rt| rt.block_on(core.history(query)),
                move |res| {
                    if let Ok(rows) = res {
                        let _ = tx.send(VmResult::ActivityLabelRefresh { asset_id, rows });
                    }
                },
            );
        }
    }

    /// Apply one label re-read page (the `VmResult::ActivityLabelRefresh`
    /// path; the node-less UI tests call this directly): replace the loaded
    /// rows' summaries in place — no dedupe, no paging — and sync while the
    /// screen is shown.
    pub fn apply_activity_label_refresh(&mut self, asset_id: Option<String>, rows: &[TxSummary]) {
        let ctx = match asset_id {
            Some(id) => Some(
                self.activity
                    .assets()
                    .iter()
                    .find(|a| a.asset_id == id)
                    .cloned()
                    .unwrap_or_else(|| activity::AssetRef::of_id(&id)),
            ),
            None => None,
        };
        self.activity.refresh_loaded(ctx, rows);
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// Fetch the activity aux (futures locks + held assets) on the command
    /// thread; the result lands through [`VmResult::ActivityAux`].
    fn issue_aux(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                let futures = rt.block_on(core.futures());
                let assets = rt.block_on(core.assets());
                (futures, assets, rt.block_on(core.history_kinds()).ok())
            },
            move |res| match res {
                Ok((futures, assets, kinds)) => {
                    let _ = tx.send(VmResult::ActivityAux {
                        futures,
                        assets,
                        kinds,
                    });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::ActivityError);
                }
            },
        );
    }

    // ── Future badges (P6-X76b) ─────────────────────────────────────────────

    /// Hand the futures locks to every screen that shows future badges (Home's
    /// recent rows, Activity (its Futures filter too) and the transaction
    /// detail) and mark them for their next write. Home is written now if
    /// shown; the callers sync Activity and the detail.
    fn store_future_locks(&mut self, locks: Vec<FutureLock>) {
        self.home.set_futures(locks.clone());
        self.tx_detail.set_futures(locks.clone());
        self.activity.set_futures(locks);
        self.sections.home.dirty = true;
        self.sections.activity.dirty = true;
        self.sections.tx_detail.dirty = true;
        self.sync_home();
    }

    /// Apply the future-badge read (`VmResult::FutureBadges`; the node-less
    /// UI tests call this directly as their seed): every screen's badges
    /// follow, and the shown one is written.
    pub fn apply_future_badges(&mut self, locks: Vec<FutureLock>) {
        self.store_future_locks(locks);
        match self.route() {
            Screen::Activity => self.sync_activity(),
            Screen::TxDetail => self.sync_tx_detail(),
            _ => {}
        }
    }

    /// Read the futures locks for the badges on the command thread; the
    /// result lands through [`VmResult::FutureBadges`]. One read at a time:
    /// an ask while one is in flight is kept for the tick. A `None` handle
    /// (node-less UI tests) issues nothing; those tests seed through
    /// [`Self::apply_future_badges`].
    fn issue_future_badges(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        if self.badges_in_flight {
            self.badges_due = true;
            return;
        }
        self.badges_in_flight = true;
        self.badges_due = false;
        self.badges_last = Some(Instant::now());
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.futures()),
            move |res| {
                let _ = tx.send(VmResult::FutureBadges { locks: res.ok() });
            },
        );
    }

    /// The screens that show future badges.
    const fn badge_route(s: Screen) -> bool {
        matches!(s, Screen::Home | Screen::Activity | Screen::TxDetail)
    }

    /// Whether a badge read goes out now: [`Self::wallet_moved_for_badges`]
    /// passes `moved = true` (a flush moved the wallet — a new tip or a tx),
    /// [`Self::serve_due_badges`] passes `false` (the tick).
    fn badge_read(&self, moved: bool) -> BadgeRead {
        if !Self::badge_route(self.route()) {
            return BadgeRead::No;
        }
        let gap_passed = self
            .badges_last
            .is_none_or(|t| t.elapsed() >= FUTURE_BADGE_GAP);
        if moved {
            // A wallet move: read now, unless the last read is inside the
            // gap or one is already in flight — then keep the ask for the
            // tick.
            if gap_passed && !self.badges_in_flight {
                BadgeRead::Issue
            } else {
                BadgeRead::Defer
            }
        } else if self.badges_due && !self.badges_in_flight && gap_passed {
            // The tick: a kept ask goes out once the gap has passed.
            BadgeRead::Issue
        } else {
            BadgeRead::No
        }
    }

    /// A flush moved the wallet (a new tip or a tx): while a screen with
    /// badges is shown, read the locks again. A future unlocks at a block
    /// (Core's flag flips there) and a new one arrives as a tx. At most once
    /// per [`FUTURE_BADGE_GAP`]; an ask inside the gap is served by the tick.
    fn wallet_moved_for_badges(&mut self) {
        match self.badge_read(true) {
            BadgeRead::Issue => self.issue_future_badges(),
            BadgeRead::Defer => self.badges_due = true,
            BadgeRead::No => {}
        }
    }

    /// The tick's half of [`Self::wallet_moved_for_badges`]: a kept ask is
    /// issued once the gap has passed (and only while a badge screen shows).
    fn serve_due_badges(&mut self) {
        if self.badge_read(false) == BadgeRead::Issue {
            self.issue_future_badges();
        }
    }

    // ── Futures screen (P5-B1-4, PLAN §7.2) ──────────────────────────────────

    /// The screen was entered: fetch the ledger's future locks (plus the tip)
    /// and sync. Idempotent — a re-entry refetches (local wallet queries,
    /// never network).
    pub fn enter_futures(&mut self) {
        self.issue_futures();
        self.sync_futures();
    }

    /// Apply the futures result (`VmResult::Futures`; the node-less UI tests
    /// call this directly as their seed): the locks (each carrying its
    /// direction), the tip, and P6-X130 the page's futures history.
    pub fn apply_futures(&mut self, locks: Vec<FutureLock>, tip: u32, history: Vec<TxSummary>) {
        // 0 = no tip seen yet: keep the last real tip (a 0 would corrupt the
        // height countdown).
        if tip > 0 {
            self.futures.set_tip(tip);
        }
        // P6-X76b: the same locks feed every screen's future badges.
        self.store_future_locks(locks.clone());
        self.futures.set_locks(locks);
        // P6-X130: the page's history rows (newest first; the read caps them).
        self.futures.set_history(history);
        if self.route() == Screen::Futures {
            self.sync_futures();
        }
    }

    /// The screen's wall-clock tick (the Timer fires while it is visible;
    /// decision 1): advance the time reference and re-sync the countdowns —
    /// only when the second actually changed and the screen is shown.
    pub fn on_futures_tick(&mut self) {
        if self.route() == Screen::Futures && self.futures.tick(home::unix_now()) {
            self.sync_futures();
        }
    }

    /// Issue the futures fetch on the command thread; the result lands
    /// through [`VmResult::Futures`]. A `None` handle (node-less UI tests)
    /// issues nothing — those tests seed rows through [`Self::apply_futures`].
    fn issue_futures(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                let locks = rt.block_on(core.futures());
                // P6-X130: the page's futures history — this wallet's type-7
                // transactions (received AND sent futures), newest first, the
                // newest 100. Same command thread as the locks (never the UI
                // thread); the `futures_history` filter is the ledger read, so
                // the lock clears the rows, not this read.
                let history = rt.block_on(core.history(HistoryQuery {
                    futures_history: true,
                    limit: Some(crate::vm::futures::HISTORY_LIMIT as u32),
                    ..Default::default()
                }));
                // `snapshot` is the cheap cached read (sync — no runtime hop).
                // (P6-FUT-2: the split is each lock's own `direction` field,
                // so the per-lock `tx_detail` nets fetch is gone.)
                let tip = core.snapshot().tip_height;
                (locks, tip, history)
            },
            move |res| match res {
                Ok((locks, tip, history)) => {
                    let _ = tx.send(VmResult::Futures {
                        locks,
                        tip,
                        history,
                    });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::FuturesError);
                }
            },
        );
    }

    // ── Settings screens (P5-B3-1, PLAN §7.2) ───────────────────────────────

    /// The loaded `gui.toml` handed over by `main` (the screens seed their
    /// fields from it; the settings saves write it back).
    pub fn apply_gui_config(&mut self, cfg: GuiConfig) {
        // P6-F006 item 1: fix-on-load — tighten gui.toml to 0600 (it holds
        // the SOCKS5/Electrum settings and is otherwise created 0644 minus
        // umask). Best-effort.
        #[cfg(unix)]
        Self::tighten_gui_toml(&cfg.data_dir);
        // P6-V13 (finding 019): whether the explorer notice was accepted.
        self.tx_detail
            .set_explorer_notice_seen(cfg.explorer_notice_seen);
        // P6-V31: the Electrum pin file lives in the same data dir.
        self.cert_pins.set_data_dir(cfg.data_dir.clone());
        // P6-X13: no Save goes inside it.
        self.data_dir = Some(cfg.data_dir.clone());
        // P6-V21: the nudge's saved answer.
        self.second_factor_apply_gui_config(&cfg);
        self.settings.apply_gui_config(cfg);
        // P6-L0: the boot order runs `start()` BEFORE this (so its sync
        // wrote the defaults) — and the app may open on a screen that is
        // not Settings, whose visit would otherwise be the first to write
        // the choice globals. Refresh them from the settings VM that just
        // took the saved values, so the language picker row shows the
        // saved language wherever the app opens.
        settings::sync_to_global(&self.app, &self.settings);
        // P6-V15 (finding 024): Home's peers pill follows the loaded switch.
        self.home.set_show_peers(self.settings.show_peers_on_home());
        self.sync_home();
        if self.route() == Screen::Settings {
            self.sync_settings();
        }
        if self.route() == Screen::SettingsNetwork {
            self.sync_network();
        }
        if self.route() == Screen::SettingsSecurity {
            self.sync_security();
        }
        if self.route() == Screen::About {
            self.sync_about();
        }
    }

    /// The idle limit currently in force (decision 3: gui.toml's
    /// `auto_lock_minutes`, updated by a valid auto-lock edit).
    #[must_use]
    pub fn auto_lock_limit(&self) -> Duration {
        self.auto_lock
    }

    /// A navigation entered the settings screen (P5-B3-1b): a FRESH shared
    /// services VM plus the auto-load — every visit reads the wallet's
    /// current values (the currency chips' read-modify-write may have moved
    /// `fiat_currency` out from under a stale base since the last visit).
    pub fn enter_settings(&mut self) {
        self.settings.reset_services();
        // P6-V41b: a fresh visit loads at once (no back-off carried over).
        self.settings_retry.reset();
        self.start_services_load();
        // P6-AS9b: the asset-name check's switch has its own setting.
        self.read_name_check();
    }

    /// Start the `Core::settings` load for the settings screen's services
    /// section (P5-B3-1b): a no-op while a load is in flight or after one
    /// landed (the shared VM's own guard).
    pub fn start_services_load(&mut self) {
        if !self.settings.begin_services_load() {
            return;
        }
        self.settings_loads += 1;
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.settings()),
                    move |res| {
                        let _ = tx.send(VmResult::SettingsServicesLoad(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SettingsServicesLoad(Err(CoreError::NotStarted)));
            }
        }
    }

    /// Auto-load the wallet's settings while the SETTINGS screen is shown
    /// (P5-B3-1b; mirrors `autoload_services` — fired from the pump until
    /// the load lands, so a wallet that arrives later lights the section up
    /// without a reload click). P6-V41b (finding 069 item 2): a failing
    /// load backs off in pump passes, like `autoload_services`.
    pub fn autoload_settings_services(&mut self) {
        if self.router.current() != Screen::Settings {
            return;
        }
        if !self.settings_retry.ready() {
            return;
        }
        self.start_services_load();
    }

    /// A service changed on the settings screen: save it at once. Only the
    /// three service fields change, read and written in one Core call (a
    /// currency pick beside it is never undone); the result lands through
    /// [`VmResult::SettingsServicesSave`].
    pub fn request_services_save(&mut self) {
        self.note_activity();
        let Some(payload) = self.settings.begin_services_save() else {
            // A save is in flight (its result saves this change too), or no
            // wallet is loaded (the error line shows).
            self.sync_settings();
            return;
        };
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| match rt.block_on(core.settings()) {
                        Ok(mut s) => {
                            s.services.fiat_price = payload.services.fiat_price;
                            s.services.update_check = payload.services.update_check;
                            s.services.ipfs_previews = payload.services.ipfs_previews;
                            rt.block_on(core.set_settings(s))
                        }
                        Err(e) => Err(e),
                    },
                    move |res| {
                        let _ = tx.send(VmResult::SettingsServicesSave(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SettingsServicesSave(Err(CoreError::NotStarted)));
            }
        }
        self.sync_settings();
    }

    // ── Security screen (P5-B3-2, PLAN §7.2) ──────────────────────────────

    /// A navigation entered the security screen (P5-B3-2): a FRESH VM — the
    /// previous visit's words were wiped when the screen was left
    /// (decision 1); the auto-lock field seeds from the settings VM (the
    /// `gui.toml` owner, decision 3).
    pub fn enter_security(&mut self) {
        // P6-V20: the weak-password line belongs to the unlocked session,
        // not to one visit — carry it into the fresh VM.
        let weak = !self.security.weak_password_line().is_empty();
        // P6-X04 (finding 121): a Show-words request of the earlier visit
        // is dropped with its page — its result must not land on this one.
        if self.security.words_in_flight() {
            self.stale_words_results = self.stale_words_results.saturating_add(1);
        }
        self.security = settings_security::SettingsSecurityVm::new();
        self.security.set_weak_password(weak);
        self.sync_security();
        // P6-V19c: the switch and the code boxes follow Core's answer (the
        // switch stays disabled until it lands).
        self.request_lock_status();
    }

    /// "Hide words" fired (P6-V14, finding 020): the same wipe as leaving
    /// the screen — the zeroized storage and the UI model clear, and the
    /// password box and "Show words" come back (the box was cleared at the
    /// reveal).
    pub fn hide_words(&mut self) {
        self.note_activity();
        self.security.clear_words();
        self.sync_security();
    }

    /// The shown words' clock at `now` (P6-V14): at the 5:00 limit they
    /// hide; before it the Hide row's countdown moves (pushed only when its
    /// text changes). The 200 ms tick calls it with `Instant::now()`; the
    /// limit runs from the reveal, so activity never extends it.
    pub fn on_words_tick(&mut self, now: Instant) {
        if self.security.words_hide_due(now) {
            self.security.clear_words();
            self.sync_security();
            return;
        }
        self.sync_words_countdown(now);
    }

    /// The window came to the front or left it (P6-V14): when it leaves —
    /// another window in front, minimized, where a screen-share or a
    /// screenshot tool may be starting — the shown words hide at once.
    pub fn on_window_front_changed(&mut self, in_front: bool) {
        if !in_front && self.security.has_words() {
            self.security.clear_words();
            self.sync_security();
        }
    }

    /// Whether the window is in front: not minimized and, on the winit
    /// backend, holding the focus. Other backends (the headless tests, the
    /// software `--smoke` run) have no winit window and count as in front.
    fn window_in_front(&self) -> bool {
        use slint::winit_030::WinitWindowAccessor;
        let w = self.app.window();
        !w.is_minimized() && w.with_winit_window(|ww| ww.has_focus()).unwrap_or(true)
    }

    /// Push the Hide row when it changed (P6-V14).
    fn sync_words_countdown(&mut self, now: Instant) {
        if let Some(row) = self.security.take_countdown_change(now) {
            let s = self.app.global::<SecurityGlobal>();
            s.set_hide_countdown(row.text.into());
            s.set_hide_warning(row.warning);
            s.set_hide_countdown_label(row.label.into());
        }
    }

    /// The "Show words" button fired (P5-B3-2 decision 1): the password is
    /// read ONCE from the global (user input), validated, and
    /// `Core::export_words` is fired with a `SecretString` (closed lane —
    /// the VM holds no plaintext). The result lands in
    /// [`VmResult::WordsExport`].
    pub fn request_export_words(&mut self) {
        self.note_activity();
        // P5-FX-014 (Fable 014): the field read lands straight in the
        // `SecretString` that rides the call — no plain `String` copy.
        let password: SecretString = Zeroizing::new(
            self.app
                .global::<SecurityGlobal>()
                .get_words_password()
                .to_string(),
        );
        if !self.security.begin_show_words(&password) {
            // The validation error shows (empty password).
            self.sync_security();
            return;
        }
        // P6-V19c: the code box (shown with two-step on, or once Core asked)
        // rides as a `SecretString` too; a blank box rides as `None` (Core
        // then answers `SecondFactorRequired` with two-step on, or ignores
        // it without).
        let code = self.read_code(|g| g.get_words_code());
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.export_words_with_code(password, code)),
                    move |res| {
                        let _ = tx.send(VmResult::WordsExport(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::WordsExport(Err(CoreError::NotStarted)));
            }
        }
        // The password field clears once the call has been taken (the
        // result's sync writes only the outcome back — never the
        // password); a refusal clears it again through the VM's latch.
        let g = self.app.global::<SecurityGlobal>();
        g.set_words_password(SharedString::new());
        g.set_words_code(SharedString::new());
        self.sync_security();
    }

    /// P6-V19c: read a code box once into a `SecretString` (`None` when it
    /// is blank). The box itself is cleared by the caller.
    fn read_code(&self, get: impl Fn(&SecurityGlobal<'_>) -> SharedString) -> Option<SecretString> {
        let g = self.app.global::<SecurityGlobal>();
        let code: SecretString = Zeroizing::new(get(&g).to_string());
        if code.trim().is_empty() {
            None
        } else {
            Some(code)
        }
    }

    /// The "Change password" button fired (P5-B3-2 decision 2: old, then
    /// new TWICE): the three fields are read once from the global,
    /// validated, and `Core::change_password` is fired with `SecretString`s
    /// (closed lane — the VM stores nothing). The result lands in
    /// [`VmResult::PasswordChange`]; success toasts, either way the fields
    /// clear once (the VM's latch).
    pub fn request_change_password(&mut self) {
        self.note_activity();
        let g = self.app.global::<SecurityGlobal>();
        // P5-FX-014 (Fable 014): the three reads land straight in
        // `SecretString`s; the confirm copy wipes after the comparison.
        let old: SecretString = Zeroizing::new(g.get_old_password().to_string());
        let new: SecretString = Zeroizing::new(g.get_new_password().to_string());
        let mut confirm: SecretString = Zeroizing::new(g.get_confirm_password().to_string());
        if !self.security.begin_change_password(&old, &new, &confirm) {
            // The validation error shows (an empty field / a mismatch).
            self.sync_security();
            return;
        }
        confirm.zeroize(); // the comparison is done — the copy never rides
        let code = self.read_code(|g| g.get_change_code());
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.change_password_with_code(old, new, code)),
                    move |res| {
                        let _ = tx.send(VmResult::PasswordChange(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::PasswordChange(Err(CoreError::NotStarted)));
            }
        }
        // The three fields clear once the call has been taken (the result's
        // sync writes only the outcome back).
        let g = self.app.global::<SecurityGlobal>();
        g.set_old_password(SharedString::new());
        g.set_new_password(SharedString::new());
        g.set_confirm_password(SharedString::new());
        g.set_change_code(SharedString::new());
        self.sync_security();
    }

    /// P6-V19c: the "Ask again before sending" switch was flipped: the
    /// prompt opens for the other position (password, plus the code when
    /// turning it off with two-step on). The switch goes back to Core's
    /// value until Core agrees.
    pub fn on_ask_again_changed(&mut self) {
        self.note_activity();
        self.security.ask_again_toggled();
        self.sync_security();
    }

    /// P6-V19c: the prompt's "Turn on" / "Turn off" fired: the password and
    /// the code are read once into `SecretString`s and `Core::set_ask_again`
    /// is fired; the result lands in [`VmResult::AskAgain`]. The two boxes
    /// clear once the call has been taken; a refusal clears them again.
    pub fn request_set_ask_again(&mut self) {
        self.note_activity();
        let password: SecretString = Zeroizing::new(
            self.app
                .global::<SecurityGlobal>()
                .get_ask_password()
                .to_string(),
        );
        let Some(on) = self.security.begin_set_ask_again(&password) else {
            self.sync_security();
            return;
        };
        let code = self.read_code(|g| g.get_ask_code());
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.set_ask_again(on, password, code)),
                    move |res| {
                        let _ = tx.send(VmResult::AskAgain(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::AskAgain(Err(CoreError::NotStarted)));
            }
        }
        let g = self.app.global::<SecurityGlobal>();
        g.set_ask_password(SharedString::new());
        g.set_ask_code(SharedString::new());
        self.sync_security();
    }

    /// P6-V19c: the prompt's Cancel: it closes, its boxes clear and the
    /// switch stays where it was (ignored while the call runs).
    pub fn cancel_ask_prompt(&mut self) {
        self.note_activity();
        self.security.cancel_ask_prompt();
        self.sync_security();
    }

    /// P6-V19c: "Lock now" on the Security page locks the wallet the way the
    /// top strip's padlock does (P6-V10): Core locks, and its answer shows
    /// the lock screen (which empties every secret box).
    pub fn security_lock_now(&mut self) {
        if self.route() == Screen::Lock {
            return;
        }
        self.request_core_lock();
    }

    /// P6-V19c: Core's code wait on the Security page counts down at `now`
    /// (pushed only when a number changed).
    pub fn on_security_tick(&mut self, now: Instant) {
        if self.security.tick(now) {
            self.sync_security();
        }
    }

    /// The auto-lock field was edited (P5-B3-2 decision 3): LIVE validation
    /// in the settings VM (the `gui.toml` owner) — the error line shows
    /// under the field as the user types; a VALID value persists at once
    /// and the idle limit takes effect immediately (feeds
    /// [`Self::auto_lock_limit`], which drives `lock.rs`).
    pub fn on_auto_lock_edited(&mut self, text: &str) {
        self.settings.set_auto_lock(text);
        let Some(minutes) = self.settings.auto_lock_value() else {
            // Invalid (or empty): the error line shows, nothing persists.
            self.sync_security();
            return;
        };
        if self.settings.gui_is_loaded() {
            match self.settings.set_auto_lock_minutes(minutes) {
                Ok(()) => {
                    // Persisted to `gui.toml`: the limit feeds the lock NOW —
                    // the next idle tick measures against the new value.
                    self.auto_lock = Duration::from_secs(u64::from(minutes) * 60);
                }
                Err(e) => {
                    // The write failed: revert the field to the last saved
                    // value and toast (the field's error line goes — the toast
                    // carries the failure).
                    self.settings.revert_auto_lock();
                    self.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: crate::i18n::tr_args(
                            "Saving the auto-lock failed: {}",
                            &[&e.to_string()],
                        ),
                        sticky: false,
                    });
                }
            }
        }
        // No `gui.toml` loaded (a test that skips `apply_gui_config`): the
        // edit validated and showed; there is nothing to persist and no
        // failure to report — entering the screen stays toast-free.
        self.sync_security();
    }

    /// The "Check for updates" button fired (P5-B3-2 decision 4):
    /// `Core::update_info` is metadata only (nothing is downloaded or
    /// installed); the result lands in [`VmResult::UpdateCheck`] and the VM
    /// re-checks the URL before the link line renders.
    pub fn request_update_check(&mut self) {
        self.note_activity();
        if !self.about.begin_update_check() {
            return; // one check at a time (the button is disabled anyway)
        }
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.update_info()),
                    move |res| {
                        // `None` = the check is off or the fetch failed —
                        // the tag line hides (a failure is not an error
                        // state here: metadata is optional).
                        let info = res.ok().flatten();
                        let _ = tx.send(VmResult::UpdateCheck(info));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::UpdateCheck(None));
            }
        }
        self.sync_about();
    }

    /// P6-X89: the About maker's mark or the `6uplabs.com` line was
    /// pressed: open the makers' site through the About opener seam.
    pub fn about_open_maker_site(&mut self) {
        self.open_about_url(about::MAKER_SITE_URL);
    }

    /// P6-X89: the About credits' source line was pressed: open the GitHub
    /// source-and-releases page.
    pub fn about_open_source_page(&mut self) {
        self.open_about_url(about::SOURCE_URL);
    }

    /// About's "Report a problem": the repo's issues page
    /// ([`about::PROBLEMS_URL`]) in the browser.
    pub fn about_open_problems_page(&mut self) {
        self.open_about_url(about::PROBLEMS_URL);
    }

    /// P6-X89: the shared About-link launcher: build the per-platform
    /// command (the explorer links' launcher mapping) and hand it to the
    /// opener — `tx_detail::spawn_browser` in production, the UI tests'
    /// recorder. A spawn failure toasts (never dies silently); a refused
    /// URL can't happen for the constant https URLs.
    fn open_about_url(&mut self, url: &str) {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        let outcome =
            about::site_browser_command(tx_detail::Platform::current(), url, &system_root)
                .map_err(|refused| std::io::Error::new(std::io::ErrorKind::InvalidInput, refused))
                .and_then(|cmd| (self.about_opener)(&cmd));
        if let Err(e) = outcome {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_args("Could not open the link: {}", &[&e.to_string()]),
                sticky: false,
            });
        }
    }

    /// Write the `Security` global from the VM (P5-B3-2): the auto-lock
    /// field + error (the settings VM owns the value), the show-words
    /// password outcome (the field itself is user input — written only on
    /// a refusal's one-shot clear), the words model (read-only display) and
    /// the change-password fields' outcome + strength hint. The one-shot
    /// clear latches consume here, hence the mutable self.
    fn sync_security(&mut self) {
        let s = self.app.global::<SecurityGlobal>();
        let sec = &mut self.security;
        // Auto-lock: the settings VM is the source (it owns `gui.toml`).
        // P6-V01: written only when the VM's text moved since the last
        // write (a seed or a revert) — see `auto_lock_pushed`.
        let auto_lock = self.settings.auto_lock_text();
        if self.auto_lock_pushed.as_deref() != Some(auto_lock) {
            s.set_auto_lock(auto_lock.into());
            self.auto_lock_pushed = Some(auto_lock.to_owned());
        }
        s.set_auto_lock_error(crate::i18n::tr_dyn(self.settings.auto_lock_error()).into());
        // Show words (the backup).
        if sec.take_clear_words_password() {
            s.set_words_password(SharedString::new());
            s.set_words_code(SharedString::new());
        }
        s.set_words_error(sec.words_error().into());
        // P6-V19c: the words' code box (two-step on, or Core asked).
        s.set_words_code_shown(sec.words_code_shown());
        s.set_words_code_error(sec.words_code_error().into());
        s.set_words_waiting(sec.words_waiting());
        s.set_show_in_flight(sec.words_in_flight());
        // P5-FX-014 (Fable 014): the revealed-words model rebuilds ONLY when
        // the words changed (the dirty flag) — a keystroke in a password
        // field runs this sync but no longer re-clones the seeds into a
        // fresh model. Built straight from the zeroized storage, with no
        // intermediate `Vec<String>`.
        if sec.refresh_words_model() {
            let words: Vec<SharedString> = sec
                .words_ref()
                .iter()
                .map(|w| SharedString::from(w.as_str()))
                .collect();
            s.set_words(slint::ModelRc::from(words.as_slice()));
        }
        s.set_has_words(sec.has_words());
        // Change password.
        if sec.take_clear_change_fields() {
            s.set_old_password(SharedString::new());
            s.set_new_password(SharedString::new());
            s.set_confirm_password(SharedString::new());
            s.set_change_code(SharedString::new());
        }
        s.set_change_error(crate::i18n::tr_dyn(sec.change_error()).into());
        s.set_checks(sec.new_checklist().to_ui());
        s.set_weak_password_line(crate::i18n::tr(sec.weak_password_line()).as_ref().into());
        s.set_change_in_flight(sec.change_in_flight());
        s.set_change_code_shown(sec.change_code_shown());
        s.set_change_code_error(sec.change_code_error().into());
        s.set_change_waiting(sec.change_waiting());
        // P6-V19c: the "Ask again before sending" switch and its prompt.
        // The switch is two-way bound: writing Core's value here puts it
        // back after a flip until Core agrees.
        if sec.take_clear_ask_fields() {
            s.set_ask_password(SharedString::new());
            s.set_ask_code(SharedString::new());
        }
        s.set_ask_again(sec.ask_again());
        s.set_ask_known(sec.ask_known());
        s.set_ask_prompt_open(sec.ask_prompt_open());
        s.set_ask_prompt_text(sec.ask_prompt_text().into());
        s.set_ask_confirm_text(sec.ask_confirm_text().into());
        s.set_ask_error(sec.ask_error().into());
        s.set_ask_code_shown(sec.ask_code_shown());
        s.set_ask_code_error(sec.ask_code_error().into());
        s.set_ask_note(sec.ask_note().into());
        s.set_ask_in_flight(sec.ask_in_flight());
        s.set_ask_waiting(sec.ask_waiting());
        // P6-V14: the Hide row (a reveal starts it, a hide empties it).
        self.sync_words_countdown(Instant::now());
        // P6-V21: the two-step section and its Turn off prompt.
        self.sync_two_step_section();
    }

    /// Write the `About` global from the VM (P5-B3-2 decision 4): the
    /// version, the latest-release tag, the GATED release-notes URL (empty
    /// for anything that is not a verified release page of this repo) and
    /// the in-flight flag. The update-check's pump arm calls it; tests
    /// call it after a direct `about_mut()` change (there is no `Core`
    /// to drive the arm in the node-less About test).
    pub fn sync_about(&self) {
        let a = self.app.global::<AboutGlobal>();
        let about = &self.about;
        a.set_version(about.version().into());
        // The one publisher (P6-G19): the maker line, the logo's label and
        // the copyright caption all read it.
        a.set_publisher(about::AboutVm::publisher().into());
        a.set_update_tag(about.update_tag().into());
        a.set_release_notes_url(about.release_notes_url().into());
        a.set_update_newer(about.update_newer());
        a.set_checking(about.checking());
    }

    /// A currency chip fired (decision 2): the chip index is by definition
    /// in the fixed list; the persist is a read-modify-write of
    /// `Core::set_settings` on `ServicesSettings::fiat_currency`, and the
    /// result lands through [`VmResult::Currency`] (a failure reverts).
    /// An out-of-range choice changes nothing (the UI never sends one —
    /// the callback carries no argument, so the index comes from the
    /// `Settings` global the chip set before firing).
    pub fn on_currency_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_currency_choice();
        let Some(code) = settings::CURRENCIES.get(usize::try_from(i).unwrap_or(usize::MAX)) else {
            self.sync_settings();
            return;
        };
        let prev = match self.settings.propose_currency(code) {
            Some(prev) => prev,
            None => {
                // The VM refused it (the error shows under the chips).
                self.sync_settings();
                return;
            }
        };
        if let Some(h) = self.handle.clone() {
            self.settings.mark_currency_pending(prev);
            let tx = self.results_tx.clone();
            h.call(
                move |core, rt| match rt.block_on(core.settings()) {
                    Ok(mut s) => {
                        s.services.fiat_currency = code.to_string();
                        rt.block_on(core.set_settings(s))
                    }
                    Err(e) => Err(e),
                },
                move |res| {
                    let _ = tx.send(VmResult::Currency(flatten_result(res)));
                },
            );
        }
        self.sync_settings();
    }

    /// The explorer-links toggle changed (decision 2: persists to
    /// `gui.toml` at once; a write failure toasts and the toggle reverts —
    /// the VM keeps its last saved value on an `Err`). P6-V13 (finding 019,
    /// bug 1): the saved value reaches the tx detail at once — no restart.
    pub fn on_explorer_links(&mut self) {
        self.note_activity();
        let on = self.app.global::<SettingsGlobal>().get_explorer_links();
        if let Err(e) = self.settings.set_explorer_links(on) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.tx_detail
            .set_explorer_links(self.settings.explorer_links());
        self.sync_tx_detail();
        self.sync_settings();
    }

    /// A theme row fired (decision 2: applied at once — the `Theme` global's
    /// `dark` flag follows `theme.is_dark()` on the sync; `gui.toml`
    /// persists the choice). An out-of-range index means light (the default
    /// — the UI never sends one; the choice comes from the `Settings`
    /// global the row set before firing).
    pub fn on_theme_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_theme_choice();
        let theme = settings::theme_from_choice(i);
        if let Err(e) = self.settings.set_theme(theme) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.sync_settings();
    }

    /// A colour-scheme chip fired (P6-THEMES: applied at once — the `Theme` global's
    /// `scheme` follows on the sync; `gui.toml` persists the choice). An out-of-range
    /// index means Raptoreum Classic.
    pub fn on_scheme_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_scheme_choice();
        let scheme = crate::config::Scheme::from_index(i);
        if let Err(e) = self.settings.set_scheme(scheme) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.sync_settings();
    }

    /// A language was picked (P6-L0: Settings and the Welcome screen; `index`
    /// into the filtered list): every text follows at once, `gui.toml` keeps it.
    pub fn on_language_picked(&mut self, index: i32) {
        self.note_activity();
        if let Err(e) = self.settings.pick_language(index) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        // P6-L8: what is kept between passes is built again in the new
        // language (the sections are all marked by `note_activity`).
        self.restore_months_for = None;
        self.import_months_for = None;
        self.receive.mark_rows_dirty();
        self.assets.forget_written();
        self.sync_send_form();
        self.export_zone_changed();
        self.sync_settings(); // the list's own text, also on the Welcome screen
        self.sync_restore_backup(); // "No file chosen yet.", written at the start
        self.sync_security();
        self.sync_tools();
        self.sync_all();
    }

    /// The language list's search line changed.
    pub fn on_language_search_edited(&mut self) {
        self.note_activity();
        let text = self.app.global::<SettingsGlobal>().get_language_search();
        self.settings.set_language_search(&text);
        self.sync_settings();
    }

    /// A Time format chip fired (P6-V44: persists at once; every time on
    /// screen follows without a restart). The row set `time-format-choice`
    /// before firing: 1 = 24-hour, anything else 12-hour (the default).
    pub fn on_time_format_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_time_format_choice();
        let format = if i == 1 {
            crate::config::TimeFormat::H24
        } else {
            crate::config::TimeFormat::H12
        };
        let res = self.settings.set_time_format(format);
        self.after_time_setting(res);
    }

    /// A Decimal places chip fired (P6-X37, the owner, 11-26: persists at once;
    /// every browsed amount follows without a restart). The row set
    /// `rtm-decimals-choice` (0..=8) before firing; anything else is the
    /// default 2. A failed write toasts and the chips revert on the sync.
    pub fn on_rtm_decimals_selected(&mut self) {
        self.note_activity();
        let i = self
            .app
            .global::<SettingsGlobal>()
            .get_rtm_decimals_choice();
        if let Err(e) = self
            .settings
            .set_rtm_decimals(format::valid_rtm_decimals(i64::from(i)))
        {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        // Every screen with a browsed amount is rewritten: at once when
        // shown, else by the pass that shows it (the P6-V41b sections).
        self.sections.home.dirty = true;
        self.sections.activity.dirty = true;
        self.sync_home();
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
        self.sync_futures();
        // Receive rebuilds its address rows only when marked (P6-X37 review
        // C1): mark them, so the next visit shows the new decimals.
        self.receive.mark_rows_dirty();
        self.sync_receive();
        self.sync_settings();
    }

    /// The "Manually adjust time zone" switch clicked (P6-V44): persists at
    /// once; on with no zone saved yet preselects the detected zone.
    pub fn on_time_zone_manual_changed(&mut self) {
        self.note_activity();
        let on = self.app.global::<SettingsGlobal>().get_time_zone_manual();
        let res = self.settings.set_time_zone_manual(on, home::unix_now());
        self.after_time_setting(res);
    }

    /// A zone picked in the drop-down (P6-V44; `index` into its filtered
    /// list): persists at once.
    pub fn on_time_zone_picked(&mut self, index: i32) {
        self.note_activity();
        let res = self.settings.pick_time_zone(index);
        self.after_time_setting(res);
    }

    /// The drop-down's search line edited (P6-V44): the list filters.
    pub fn on_time_zone_search_edited(&mut self) {
        self.note_activity();
        let text = self.app.global::<SettingsGlobal>().get_time_zone_search();
        self.settings.set_time_zone_search(&text);
        self.sync_settings();
    }

    /// After a Time change (P6-V44): a failed write toasts (the control
    /// reverts on the sync); either way every screen that shows a time is
    /// rewritten — at once when shown, else by the pass that shows it (the
    /// P6-V41b sections), so no time text outlives the change.
    fn after_time_setting(&mut self, res: Result<(), settings::SettingsSaveError>) {
        if let Err(e) = res {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.sections.home.dirty = true;
        self.sections.activity.dirty = true;
        self.sections.tx_detail.dirty = true;
        self.sync_home();
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
        // The futures "about <date>" line lives on the Send form.
        self.sync_send_form();
        // P6-V46b: the export's `KitToday` (and an open sheet's zone line).
        self.export_zone_changed();
        self.sync_settings();
    }

    /// The SOCKS5 field edited (live validation; the error shows under the
    /// field as the user types).
    pub fn on_socks5_edited(&mut self) {
        self.note_activity();
        let v = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_socks5_value();
        self.settings.set_socks5(&v);
        self.sync_network();
    }

    /// The Electrum server field edited (live validation: comma-separated
    /// `host:port` entries).
    pub fn on_electrum_edited(&mut self) {
        self.note_activity();
        let v = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_electrum_value();
        self.settings.set_electrum_servers(&v);
        self.sync_network();
    }

    /// The Electrum toggle changed (mirrored; the save writes it).
    pub fn on_electrum_changed(&mut self) {
        self.note_activity();
        let on = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_electrum_enabled();
        self.settings.set_electrum_enabled(on);
        self.sync_network();
    }

    /// The "Use a SOCKS5 proxy" switch clicked (P6-V15, finding 022): the
    /// VM refuses "on" with an address that fails validation (the switch
    /// goes back off and the error line shows); Save applies it.
    pub fn on_socks5_toggled(&mut self) {
        self.note_activity();
        let on = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_socks5_enabled();
        self.settings.set_socks5_enabled(on);
        self.sync_network();
    }

    /// The "Show peers on Home" switch clicked (P6-V15, finding 024):
    /// persists to `gui.toml` at once and pushes the choice to the Home view
    /// model in the same handler, so Home changes without a restart (the
    /// step the explorer-links switch forgot, finding 019). A write failure
    /// toasts and the switch reverts.
    pub fn on_show_peers_changed(&mut self) {
        self.note_activity();
        let on = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_show_peers_on_home();
        if let Err(e) = self.settings.set_show_peers_on_home(on) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        self.home.set_show_peers(self.settings.show_peers_on_home());
        self.sync_home();
        self.sync_network();
    }

    /// Save pressed on the network screen (decision 1): validate → write
    /// `gui.toml` → `CoreHandle::restart` with the new `CoreConfig`;
    /// "Reconnecting…" shows until a `Sync`-carrying flush — the next
    /// `Sync` event (Fable 043) or the restart hook's snapshot flush
    /// (Fable 003) — clears it. A validation refusal toasts and changes
    /// nothing; a `None` handle (node-less UI tests) records the config
    /// without restarting — the tests assert on `SettingsVm::restart_config`.
    pub fn on_save_network(&mut self) {
        self.note_activity();
        let cfg = match self.settings.save_network() {
            Ok(cfg) => cfg,
            Err(e) => {
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message: crate::i18n::tr_dyn(&e.to_string()),
                    sticky: false,
                });
                self.sync_network();
                return;
            }
        };
        self.sync_network();
        let Some(h) = self.handle.clone() else {
            // Node-less UI tests: there is no core to restart — the VM
            // keeps the config recorded (the test seam asserts on it) and
            // "Reconnecting…" up; the file stays STAGED (Fable 005 item 3:
            // gui.toml is written only when a restart SUCCEEDS — the tests
            // model that with `on_network_restart_result(Ok(()))`). A
            // `Sync`-carrying flush clears "Reconnecting…" (the next `Sync`
            // event, or the restart hook's snapshot flush), exactly as the
            // real restart does (Fable 043/003).
            return;
        };
        let tx = self.results_tx.clone();
        h.restart(cfg, move |res| {
            let _ = tx.send(VmResult::NetworkRestart(res));
        });
    }

    /// The network save's restart landed (P5-B3-1 decision 1 — the
    /// `NetworkRestart` arm of the result loop): `Ok` keeps "Reconnecting…"
    /// up — the next `Sync` flush clears it — and persists the staged
    /// `gui.toml` values (Fable 005 item 3: a FAILED restart leaves the
    /// file untouched, so a mistyped value can never block the next start);
    /// `Err` drops it and toasts. Also the node-less test seam
    /// (tests/ui_settings.rs drives the result directly).
    pub fn on_network_restart_result(&mut self, res: Result<(), CoreError>) {
        let persist_err = self.settings.apply_restart_result(&res);
        if let Err(e) = &res {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_args("reconnect failed: {}", &[&e.to_string()]),
                sticky: false,
            });
        }
        if let Some(e) = persist_err {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_dyn(&e.to_string()),
                sticky: false,
            });
        }
        if self.route() == Screen::SettingsNetwork {
            self.sync_network();
        }
    }

    /// The `CoreConfig` the last network save handed to `CoreHandle::restart`
    /// (P5-B3-1 decision 1; `None` = no save yet — the node-less UI test
    /// seam, the real app asserts nothing against it).
    #[must_use]
    pub fn restart_config(&self) -> Option<&CoreConfig> {
        self.settings.restart_config()
    }

    /// Write the `Futures` global from the futures VM (P5-B1-4): the rows of
    /// both sections (only while its screen is shown, like activity).
    fn sync_futures(&mut self) {
        futures::sync_to_global(&self.app, &mut self.futures);
    }

    /// Write the `Settings` global from the settings VM (P5-B3-1): the
    /// currency picker choice + error, explorer links, the theme choice and
    /// the `Theme` global's `dark` flag (decision 2: applied at once).
    fn sync_settings(&self) {
        settings::sync_to_global(&self.app, &self.settings);
    }

    /// Write the `SettingsNetwork` global from the settings VM (P5-B3-1):
    /// the read-only peers line, the SOCKS5 field (+ error), Electrum
    /// (+ error) and the "Reconnecting…" state (decision 1).
    fn sync_network(&mut self) {
        settings::sync_network_to_global(&self.app, &self.settings);
        // P6-V01 (Fable 001): the two field texts, only when the VM's text
        // moved since the last write (a gui.toml seed) — never an echo of a
        // box whose `changed` report has not run yet (see `net_pushed`).
        let g = self.app.global::<SettingsNetworkGlobal>();
        let socks5 = self.settings.socks5();
        if self.net_pushed.0.as_deref() != Some(socks5) {
            g.set_socks5_value(socks5.into());
            self.net_pushed.0 = Some(socks5.to_owned());
        }
        let electrum = self.settings.electrum_servers_text();
        if self.net_pushed.1.as_deref() != Some(electrum) {
            g.set_electrum_value(electrum.into());
            self.net_pushed.1 = Some(electrum.to_owned());
        }
        // P6-V31: the refused-certificate line and its confirm step.
        let c = &self.cert_pins;
        g.set_cert_refused_text(c.refused_text().into());
        g.set_cert_can_trust(c.can_trust());
        g.set_cert_confirm_open(c.confirm_open());
        g.set_cert_confirm_question(c.confirm_question().into());
        g.set_cert_old_short(c.old_short().into());
        g.set_cert_new_short(c.new_short().into());
    }

    /// P6-V31: "Trust the new certificate" clicked — open the confirm step
    /// (old and new short fingerprints); nothing is written yet.
    pub fn on_trust_cert_clicked(&mut self) {
        self.note_activity();
        self.cert_pins.open_confirm();
        self.sync_network();
    }

    /// P6-V31: the confirm step's Cancel — the old pin stays.
    pub fn on_trust_cert_cancelled(&mut self) {
        self.note_activity();
        self.cert_pins.cancel();
        self.sync_network();
    }

    /// P6-V31: the confirm step's Trust — the pin becomes the key the step
    /// showed (the next connection to that server uses it).
    pub fn on_trust_cert_confirmed(&mut self) {
        self.note_activity();
        if let Err(e) = self.cert_pins.confirm() {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr_args(
                    "The new certificate wasn't saved: {}",
                    &[&e.to_string()],
                ),
                sticky: false,
            });
        }
        self.sync_network();
    }
    /// Entering the receive screen (P5-B2-1 decision 1): ask Core for the
    /// CURRENT unused address (P5-FX-019a: the passive read — it allocates
    /// only when there is none, so a plain visit burns nothing) and encode
    /// its QR in the SAME command pass (P5-B0-5: the symbol never reaches
    /// the UI thread as an `Image`).
    pub fn enter_receive(&mut self) {
        // P6-X74: a "New address" panel left open closes on a fresh visit.
        self.receive.close_panel();
        self.issue_receive(ReceivePass::Current);
        self.sync_receive();
    }

    /// A "New address" press (decision 1): fetch the NEXT unused address —
    /// the allocating variant (P5-FX-019a), refused with
    /// `CoreError::TooManyUnused` once 20 unused stand. Re-entrant while
    /// one is in flight — the button stays disabled in between (the screen
    /// binds `busy`), so this is only reachable with a fresh request.
    ///
    /// P6-X74 (the owner, 11-27): the same pass first asks Core where new
    /// addresses come from. A wallet of imported keys only gets the "can't
    /// make new addresses" panel; one holding imported keys beside its own
    /// chain gets the warning until it is acknowledged. Never a silent
    /// no-op.
    pub fn new_address(&mut self) {
        self.request_new_address(ReceivePass::New);
    }

    /// The warning's "I understand, make a new address" (P6-X74): record
    /// the acknowledgement in the wallet file, then make the address, in
    /// one pass. Only from the open warning.
    pub fn confirm_new_address_warning(&mut self) {
        if !matches!(
            self.receive.panel(),
            receive::NewAddressPanel::ImportedKeyWarning { .. }
        ) {
            return;
        }
        self.request_new_address(ReceivePass::NewAcknowledged);
    }

    /// The panel's Cancel / OK (P6-X74): close it; no address is made.
    pub fn close_new_address_panel(&mut self) {
        self.note_activity();
        self.receive.close_panel();
        self.sync_receive();
    }

    /// The warning's backup buttons (P6-X74): close it and open the
    /// existing backup place — Settings → Security for the words, Tools
    /// for the encrypted wallet file. The warning shows again on the next
    /// press until it is acknowledged.
    pub fn open_new_address_backup(&mut self, words: bool) {
        self.note_activity();
        self.receive.close_panel();
        self.navigate(if words {
            Screen::SettingsSecurity
        } else {
            Screen::Tools
        });
    }

    fn request_new_address(&mut self, pass: ReceivePass) {
        // P6-V11: a typed label belongs to the address shown so far.
        self.commit_receive_label();
        if self.route() == Screen::Receive {
            self.receive.begin_fetch();
            self.sync_receive();
        }
        self.issue_receive(pass);
    }

    /// Install a test clipboard (P6-V11): the Receive copies then write
    /// through it on the UI thread, so a UI test presses the real copy
    /// controls and reads what was written. Production never calls this.
    pub fn set_test_clipboard(&mut self, clipboard: Box<dyn Clipboard>) {
        self.test_clipboard = Some(clipboard);
    }

    /// Write `text` to the clipboard (pattern 25) and post the outcome
    /// through `wrap` (a toast): the test clipboard when one is installed,
    /// else `ArboardClipboard` created on the command thread. With neither
    /// (a node-less UI test) the copy cannot run — a typed error toasts.
    /// Only ever called from an explicit press (PLAN §7 closed lane).
    fn write_clipboard(
        &mut self,
        text: Option<String>,
        wrap: fn(Result<(), ClipboardError>) -> VmResult,
    ) {
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            let _ = self
                .results_tx
                .send(wrap(Err(ClipboardError::new("nothing to copy"))));
            return;
        };
        if let Some(cb) = self.test_clipboard.as_mut() {
            let _ = self.results_tx.send(wrap(cb.copy_text(&text)));
            return;
        }
        let Some(h) = self.handle.clone() else {
            let _ = self
                .results_tx
                .send(wrap(Err(ClipboardError::new("clipboard unavailable"))));
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |_core, _rt| {
                // Created on the command thread (headless: a typed error →
                // a toast, never a panic).
                let mut cb = ArboardClipboard::new()?;
                cb.copy_text(&text)
            },
            move |res| {
                let res: Result<(), ClipboardError> = match res {
                    Ok(inner) => inner,
                    Err(e) => Err(ClipboardError::new(e.to_string())),
                };
                let _ = tx.send(wrap(res));
            },
        );
    }

    /// The copy icon beside the address (038): the PLAIN address (never
    /// the URI) — "Address copied" / "Copy failed".
    pub fn copy_address(&mut self) {
        let text = Some(self.receive.address_text());
        self.write_clipboard(text, VmResult::ReceiveCopy);
    }

    /// "Copy payment link" (062 item 9): exactly the URI the QR holds —
    /// "Payment link copied" / "Copy failed".
    pub fn copy_payment_link(&mut self) {
        let text = self.receive.payment_link();
        self.write_clipboard(text, VmResult::LinkCopy);
    }

    /// A row's copy icon (Fable 015): that row's full address.
    pub fn copy_receive_row(&mut self, index: usize) {
        let text = self.receive.row_address(index);
        self.write_clipboard(text, VmResult::ReceiveCopy);
    }

    /// A row's body or edit icon (Fable 015): save a typed label for the
    /// address shown so far, then show that row's address (its QR, its
    /// label) in part 1.
    pub fn on_receive_row_selected(&mut self, index: usize) {
        self.note_activity();
        self.commit_receive_label();
        if self.receive.select_row(index) {
            self.sync_receive();
        }
    }

    /// Enter in the label field, or the field lost focus (Fable 015).
    pub fn on_receive_label_commit(&mut self) {
        self.note_activity();
        self.commit_receive_label();
    }

    /// Leaving the Receive route (navigate / rail pick / back): save a
    /// typed label (Fable 015 — the label must not vanish with the screen).
    fn commit_receive_label_on_leave(&mut self) {
        if self.router.current() == Screen::Receive {
            self.commit_receive_label();
        }
    }

    /// Issue `Core::set_label` for the shown address when the label field
    /// differs from its saved label (an empty field deletes it). Own
    /// addresses upsert without the contact-overwrite flag (P6-BOOK-1).
    fn commit_receive_label(&mut self) {
        let Some((address, label)) = self.receive.pending_label_write() else {
            return;
        };
        let Some(h) = self.handle.clone() else {
            return; // node-less: nothing to write to
        };
        let tx = self.results_tx.clone();
        let (a, l) = (address.clone(), label.clone());
        h.call(
            move |core, rt| rt.block_on(core.set_label(a, l, false)),
            move |res| {
                let _ = tx.send(VmResult::ReceiveLabel {
                    address,
                    label,
                    result: flatten_result(res),
                });
            },
        );
    }

    /// Apply a label write's outcome (`VmResult::ReceiveLabel`).
    pub fn apply_receive_label(
        &mut self,
        address: &rl_core::Address,
        label: Option<String>,
        result: Result<(), CoreError>,
    ) {
        if let Some(e) = self.receive.apply_label_write(address, label, result) {
            tracing::error!("receive label save failed: {e}");
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr("Failed to save the label").into_owned(),
                sticky: false,
            });
        }
        self.sync_receive();
    }

    /// "Show more" (Fable 015): the next page of addresses.
    pub fn on_receive_more(&mut self) {
        let (offset, limit) = self.receive.next_page();
        self.issue_receive_list(offset, limit, true);
    }

    /// Issue a `Core::receive_addresses` page on the command thread; the
    /// result lands through [`VmResult::ReceiveList`]. Node-less tests
    /// issue nothing (they seed through [`Self::apply_receive_list`]).
    fn issue_receive_list(&mut self, offset: u32, limit: u32, append: bool) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.receive_addresses(offset, limit)),
            move |res| {
                let _ = tx.send(VmResult::ReceiveList {
                    page: flatten_result(res),
                    limit,
                    append,
                });
            },
        );
    }

    /// Apply one address-list page (`VmResult::ReceiveList`; node-less UI
    /// tests call this directly as their seed). A failure keeps the rows
    /// and toasts; P6-X17: a changed wallet file says so, and stays
    /// ([`wallet_file_changed_toast`]).
    pub fn apply_receive_list(
        &mut self,
        page: Result<Vec<rl_core::api::ReceiveAddress>, CoreError>,
        limit: u32,
        append: bool,
    ) {
        match page {
            Ok(rows) => self.receive.apply_list(rows, limit, append),
            Err(e) => {
                tracing::error!("receive_addresses failed: {e}");
                self.push_toast(if matches!(e, CoreError::WalletFileChanged) {
                    wallet_file_changed_toast()
                } else {
                    Toast {
                        kind: ToastKind::Error,
                        message: crate::i18n::tr("Failed to load your addresses").into_owned(),
                        sticky: false,
                    }
                });
            }
        }
        self.sync_receive();
    }

    /// The tx-detail txid row's copy press (P6-UI2b, pattern 25): the FULL
    /// txid goes to the clipboard THROUGH the Clipboard trait on the command
    /// thread; the outcome lands as [`VmResult::TxidCopy`] (a toast). With no
    /// handle (node-less UI tests) the copy cannot run — a typed error toasts.
    pub fn copy_txid(&mut self) {
        let Some(h) = self.handle.clone() else {
            let _ = self
                .results_tx
                .send(VmResult::TxidCopy(Err(ClipboardError::new(
                    "clipboard unavailable",
                ))));
            return;
        };
        // The full display hex is computed HERE (UI thread, cheap — the
        // clipboard write itself still runs on the command thread). Nothing
        // selected: a typed error (the row is hidden then anyway).
        let Some(txid) = self.tx_detail.txid() else {
            let _ = self
                .results_tx
                .send(VmResult::TxidCopy(Err(ClipboardError::new(
                    "no transaction selected",
                ))));
            return;
        };
        let text = txid.to_display_hex();
        let tx = self.results_tx.clone();
        h.call(
            move |_core, _rt| {
                // The clipboard object is created HERE, on the command
                // thread (headless: a typed error → a toast, never a panic).
                let mut cb = ArboardClipboard::new()?;
                cb.copy_text(&text)
            },
            move |res| {
                // Flatten the transport error into the clipboard error: the
                // screen only needs one typed outcome (a toast either way).
                let res: Result<(), ClipboardError> = match res {
                    Ok(inner) => inner,
                    Err(e) => Err(ClipboardError::new(e.to_string())),
                };
                let _ = tx.send(VmResult::TxidCopy(res));
            },
        );
    }

    // ── P6-X132: the right-click row menu (one global, every row screen) ──

    /// A row (a right click, or the Menu key / Shift+F10) opened the menu for
    /// `txid_hex` at window point `(x, y)` (`RowMenu.opened`). The copy states
    /// start greyed until the address answer lands (the read is started ONLY
    /// now — nothing is read before a menu opens). `keyboard`: the first item
    /// carries the cursor; a mouse opens it without one. Opening counts as
    /// activity, like a click.
    pub fn row_menu_opened(&mut self, txid_hex: &str, x: f32, y: f32, keyboard: bool) {
        let Ok(txid) = Txid::from_display_hex(txid_hex) else {
            return; // a row without a usable txid opens nothing
        };
        self.note_activity();
        // Edit label: base RTM rows only. Home rows are always base RTM; an
        // activity row is one unless it came from an asset-history call.
        let edit_label_visible = match self.route() {
            Screen::Home => true,
            Screen::Activity => self
                .activity
                .view_rows()
                .iter()
                .find(|r| r.summary.txid == txid)
                .is_some_and(|r| r.asset.is_none()),
            _ => false,
        };
        // View in explorer: the "Explorer links" setting on and the network
        // has an explorer (mainnet) — the tx detail's own condition.
        let explorer_visible = self.tx_detail.links_live();
        // Copy amount: the row's amount, EXACT (the row shows it rounded down
        // to the chosen decimals) — known from the loaded rows, no read.
        let net = match self.route() {
            Screen::Home => self.home.net_of(&txid),
            Screen::Activity => self
                .activity
                .view_rows()
                .iter()
                .find(|r| r.summary.txid == txid)
                .map(|r| r.summary.net_sats),
            _ => None,
        };
        let amount_plain = net.map(row_menu::plain_amount);
        self.row_menu.open(txid, x, y, keyboard);
        self.row_menu.edit_label_visible = edit_label_visible;
        self.row_menu.explorer_visible = explorer_visible;
        self.row_menu.amount_plain = amount_plain.unwrap_or_default();
        self.write_row_menu();
        self.app
            .global::<RowMenu>()
            .set_focused_item(self.row_menu.focused_item);
        self.issue_row_menu_detail(txid);
    }

    /// Issue the `Core::tx_detail` read for an open menu (the SAME read the
    /// transaction page uses); the answer lands as [`VmResult::RowMenuDetail`].
    /// A `None` handle (node-less UI tests) issues nothing — those feed
    /// [`Self::apply_row_menu_detail`] directly.
    fn issue_row_menu_detail(&mut self, txid: Txid) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.tx_detail(txid)),
            move |res| {
                let _ = tx.send(VmResult::RowMenuDetail {
                    txid,
                    detail: res.and_then(|r| r).ok().flatten(),
                });
            },
        );
    }

    /// The `Core::tx_detail` answer for an open menu landed: an answer for a
    /// different row, or one after the menu closed, is dropped (the open
    /// flag is the row's txid). Otherwise the Copy-address rule applies and
    /// the amount's plain digits are computed.
    pub fn apply_row_menu_detail(&mut self, txid: &Txid, detail: Option<TxDetail>) {
        if self.row_menu.txid != Some(*txid) {
            return;
        }
        if let Some(d) = &detail {
            self.row_menu
                .apply_detail(Some(d), params_for(self.tx_detail.network()));
            self.row_menu.amount_plain = row_menu::plain_amount(d.summary.net_sats);
        }
        self.write_row_menu();
    }

    /// `RowMenu.closed` (Esc, a press outside, a scroll, a choice, a lock):
    /// the menu is gone; no item can run after.
    pub fn row_menu_closed(&mut self) {
        if self.row_menu.txid.is_some() {
            self.close_row_menu();
        }
    }

    /// The keyboard's Up/Down stepped the menu's cursor (`RowMenu.moved`):
    /// the VM moves to the next VISIBLE slot and writes it back (the overlay
    /// shows the focus ring on it). A closed menu moves nothing.
    pub fn row_menu_moved(&mut self, delta: i32) {
        if self.row_menu.txid.is_none() {
            return;
        }
        self.row_menu.move_focused(delta);
        self.app
            .global::<RowMenu>()
            .set_focused_item(self.row_menu.focused_item);
    }

    /// Close the menu and write it (the overlay hides on `txid = ""`).
    fn close_row_menu(&mut self) {
        self.row_menu.close();
        // A cancelled/abandoned deferred action is dropped with the menu.
        self.row_menu_edit_label_pending = None;
        self.row_menu_explorer_pending = None;
        self.write_row_menu();
    }

    /// An item was chosen (`RowMenu.chosen`). The menu closes FIRST, then the
    /// action runs — so while the menu is open and the wallet locks, the close
    /// wins and no item runs.
    pub fn row_menu_choose(&mut self, item: RowMenuItemId) {
        let Some(txid) = self.row_menu.txid else {
            return; // closed (a lock won the race) — nothing runs
        };
        let edit_label = self.row_menu.edit_label_visible;
        let explorer = self.row_menu.explorer_visible;
        let address_enabled = self.row_menu.address_enabled;
        let address_value = self.row_menu.address_value.clone();
        let amount_plain = self.row_menu.amount_plain.clone();
        self.row_menu.close();
        let hex = txid.to_display_hex();
        match item {
            RowMenuItemId::ShowDetails => {
                self.open_tx_detail(hex);
            }
            RowMenuItemId::CopyTxid => {
                self.copy_row_menu_text(RowMenuCopyTarget::Txid, hex);
                self.sync_all();
            }
            RowMenuItemId::CopyAddress => {
                if address_enabled {
                    self.copy_row_menu_text(RowMenuCopyTarget::Address, address_value);
                }
                self.sync_all();
            }
            RowMenuItemId::CopyAmount => {
                self.copy_row_menu_text(RowMenuCopyTarget::Amount, amount_plain);
                self.sync_all();
            }
            RowMenuItemId::EditLabel => {
                if edit_label {
                    self.row_menu_edit_label_pending = Some(txid);
                    self.open_tx_detail(hex);
                } else {
                    self.sync_all();
                }
            }
            RowMenuItemId::ViewExplorer => {
                if explorer {
                    self.row_menu_explorer_pending = Some(txid);
                    self.open_tx_detail(hex);
                } else {
                    self.sync_all();
                }
            }
        }
    }

    /// The row menu's clipboard write (pattern 25, the tx-detail copy's):
    /// through [`Self::write_clipboard`] — the test clipboard when one is
    /// installed (the node-less UI tests read it there), else `ArboardClipboard`
    /// on the command thread; with neither the copy cannot run — a typed error
    /// toasts. `target` picks the outcome's toast words (txid reuses the
    /// transaction page's own `TxidCopy` toast).
    fn copy_row_menu_text(&mut self, target: RowMenuCopyTarget, text: String) {
        let wrap = match target {
            RowMenuCopyTarget::Txid => Self::wrap_txid_copy,
            RowMenuCopyTarget::Address => Self::wrap_address_copy,
            RowMenuCopyTarget::Amount => Self::wrap_amount_copy,
        };
        self.write_clipboard(Some(text), wrap);
    }

    fn wrap_txid_copy(res: Result<(), ClipboardError>) -> VmResult {
        VmResult::TxidCopy(res)
    }

    fn wrap_address_copy(res: Result<(), ClipboardError>) -> VmResult {
        VmResult::RowMenuCopy {
            which: row_menu::CopyWhich::Address,
            result: res,
        }
    }

    fn wrap_amount_copy(res: Result<(), ClipboardError>) -> VmResult {
        VmResult::RowMenuCopy {
            which: row_menu::CopyWhich::Amount,
            result: res,
        }
    }

    /// Write the `RowMenu` global from the VM state (the overlay shows while
    /// `txid != ""`). `focused-item` is written only at open (the keyboard's
    /// `move` owns it while open), so this touches every other property.
    fn write_row_menu(&mut self) {
        let g = self.app.global::<RowMenu>();
        let rm = &self.row_menu;
        let txid = rm.txid.map(|t| t.to_display_hex()).unwrap_or_default();
        g.set_txid(SharedString::from(txid));
        g.set_pos_x(rm.pos_x);
        g.set_pos_y(rm.pos_y);
        g.set_address_enabled(rm.address_enabled);
        g.set_address_reason(SharedString::from(rm.address_reason.as_str()));
        g.set_edit_label_visible(rm.edit_label_visible);
        g.set_explorer_visible(rm.explorer_visible);
    }

    /// A tx-detail input/output row's copy press (P6-M9, the txid row's
    /// pattern): the row's FULL address (the VM put it in the row) goes to
    /// the clipboard THROUGH the Clipboard trait on the command thread; the
    /// outcome lands as [`VmResult::ReceiveCopy`] ("Address copied" / "Copy
    /// failed"). With no handle (node-less UI tests) or no address the copy
    /// cannot run — a typed error toasts.
    pub fn copy_tx_address(&mut self, address: String) {
        let handle = self.handle.clone().filter(|_| !address.is_empty());
        let Some(h) = handle else {
            let _ = self
                .results_tx
                .send(VmResult::ReceiveCopy(Err(ClipboardError::new(
                    "clipboard unavailable or no address",
                ))));
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |_core, _rt| {
                // Created on the command thread (headless: a typed error).
                let mut cb = ArboardClipboard::new()?;
                cb.copy_text(&address)
            },
            move |res| {
                let res: Result<(), ClipboardError> = match res {
                    Ok(inner) => inner,
                    Err(e) => Err(ClipboardError::new(e.to_string())),
                };
                let _ = tx.send(VmResult::ReceiveCopy(res));
            },
        );
    }

    /// An amount field change (P5-B2-1b decision 2): the VM stores the raw
    /// text, re-validates it against the send form's RTM rules and re-encodes
    /// the QR — the `raptoreum:` URI while a valid amount stands, the bare
    /// address when the field clears (or the amount is invalid; the error
    /// line explains why).
    ///
    /// P5-FX-007 (Fable 007): a field edit is real input — it resets the
    /// idle clock (the finding: typing in Receive never did before).
    pub fn on_receive_amount_edited(&mut self, text: String) {
        self.note_activity();
        self.receive.set_amount(&text);
        self.sync_receive();
    }

    /// A label field commit (KitField reports on Enter — the send screen's
    /// pattern): the VM folds it into the URI the same way the amount is.
    ///
    /// P5-FX-007 (Fable 007): a field edit is real input (see
    /// [`Self::on_receive_amount_edited`]).
    pub fn on_receive_label_edited(&mut self, text: String) {
        self.note_activity();
        self.receive.set_label(&text);
        self.sync_receive();
    }

    /// Issue the receive fetch on the command thread; the result lands
    /// through [`VmResult::Receive`]. P5-FX-019a: `allocate=false` (screen
    /// entry) reads the lowest unused address — passive, no allocation;
    /// `allocate=true` ("New address") allocates a fresh one (the 20-unused
    /// brake applies). Both return a typed `CoreError`, so a violated
    /// precondition no longer panics — the screen keeps its previous state
    /// and toasts. A `None` handle (node-less UI tests) issues nothing —
    /// those tests seed the state through [`Self::apply_receive`] directly.
    ///
    /// P6-X74: a "New address" pass ([`ReceivePass::New`]) reads
    /// `Core::address_source` first and, when the wallet holds imported
    /// keys, lands as [`VmResult::ReceivePanel`] without allocating;
    /// [`ReceivePass::NewAcknowledged`] records the acknowledgement, then
    /// allocates. A failed acknowledgement write allocates nothing (the
    /// error toasts and the warning shows again next time).
    fn issue_receive(&mut self, pass: ReceivePass) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let network = self.receive.network();
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                // P5-FX-019a: the passive read vs the allocating action —
                // both typed (no frozen panic), so `?` carries any
                // `CoreError` (incl. `TooManyUnused`) straight to the toast.
                let address = match pass {
                    ReceivePass::Current => rt.block_on(core.current_receive_address())?,
                    ReceivePass::New => {
                        let source = rt.block_on(core.address_source())?;
                        let panel = receive::NewAddressPanel::for_source(&source);
                        if panel != receive::NewAddressPanel::None {
                            return Ok(receive::ReceiveOutcome::Panel(panel));
                        }
                        rt.block_on(core.new_receive_address())?
                    }
                    ReceivePass::NewAcknowledged => {
                        rt.block_on(core.acknowledge_imported_key_warning())?;
                        rt.block_on(core.new_receive_address())?
                    }
                };
                // P6-BOOK-2: the address's own label — the book's OWN half
                // (Core::own_labels; the book list holds contacts only) — in
                // the SAME pass. NoWallet yields an empty list (no label).
                let label = rt
                    .block_on(core.own_labels())
                    .iter()
                    .find(|(a, _)| *a == address)
                    .map(|(_, l)| l.clone());
                // The symbol in the SAME pass (P5-B0-5): the buffer — not an
                // `Image` — is what crosses to the UI thread.
                let payload = address.display(params_for(network));
                let qr = crate::qr::qr_to_pixels(&payload)
                    .map_err(|e| CoreError::Other(format!("QR encode: {e}")))?;
                Ok(receive::ReceiveOutcome::Address(receive::ReceiveData {
                    address,
                    qr,
                    label,
                }))
            },
            move |res| {
                let _ = tx.send(match flatten_result(res) {
                    Ok(receive::ReceiveOutcome::Address(data)) => VmResult::Receive(Ok(data)),
                    Ok(receive::ReceiveOutcome::Panel(panel)) => VmResult::ReceivePanel(panel),
                    Err(e) => VmResult::Receive(Err(e)),
                });
            },
        );
    }

    /// Apply the `receive_address` result (`VmResult::Receive`; node-less UI
    /// tests call this directly as their seed): the fresh address and its
    /// symbol — or the error. The 20-unused brake (P5-FX-018, the owner's
    /// D7) is explained by the screen's error line, NOT a toast (the VM
    /// reports it back); every other failure toasts with the previous state
    /// kept. P6-X17 round 2: a changed wallet file says so, and stays
    /// ([`wallet_file_changed_toast`]), as on the address list.
    pub fn apply_receive(&mut self, res: Result<receive::ReceiveData, CoreError>) {
        match res {
            Ok(data) => {
                self.receive.apply_receive(Ok(data));
                // P6-V11 (Fable 015): the list reloads from the top — a new
                // address joins it there (and screen entry fills it).
                let limit = self.receive.reload_limit();
                self.issue_receive_list(0, limit, false);
            }
            Err(e) => {
                if !self.receive.apply_receive(Err(e.clone())) {
                    tracing::error!("receive_address failed: {e}");
                    self.push_toast(if matches!(e, CoreError::WalletFileChanged) {
                        wallet_file_changed_toast()
                    } else {
                        Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr("Failed to get a receive address")
                                .into_owned(),
                            sticky: false,
                        }
                    });
                }
            }
        }
        self.sync_receive();
    }

    // ── Address book screen (P5-B2-2, PLAN §7.2 decision 2) ──────────────────

    /// The screen was entered: load the saved contacts through
    /// `Core::address_book` (a local DB read — never network) and sync.
    /// Idempotent — a re-entry refetches (the book may have changed under a
    /// label edit from the detail screen).
    pub fn enter_address_book(&mut self) {
        self.issue_address_book();
        // P6-X72: "My addresses" reloads from the top too (keeping the
        // user's paging) — a label may have changed on Receive.
        let limit = self.address_book.own_reload_limit();
        self.issue_book_own_list(0, limit, false);
        self.sync_address_book();
    }

    /// P6-X72: "Show more" under my addresses — the next page.
    pub fn on_book_own_more(&mut self) {
        self.note_activity();
        let (offset, limit) = self.address_book.own_next_page();
        self.issue_book_own_list(offset, limit, true);
    }

    /// P6-X72: issue a `Core::receive_addresses` page for "My addresses"
    /// on the command thread (a wallet-file read — never network); the
    /// result lands through [`VmResult::BookOwnList`]. Node-less tests issue
    /// nothing (they seed through [`Self::apply_book_own_list`]).
    fn issue_book_own_list(&mut self, offset: u32, limit: u32, append: bool) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.receive_addresses(offset, limit)),
            move |res| {
                let _ = tx.send(VmResult::BookOwnList {
                    page: flatten_result(res),
                    limit,
                    append,
                });
            },
        );
    }

    /// P6-X72: one "My addresses" page landed (`VmResult::BookOwnList`;
    /// node-less UI tests call this directly as their seed). A failure keeps
    /// the rows and toasts with Receive's words (a changed wallet file says
    /// so, P6-X17).
    pub fn apply_book_own_list(
        &mut self,
        page: Result<Vec<rl_core::api::ReceiveAddress>, CoreError>,
        limit: u32,
        append: bool,
    ) {
        match page {
            Ok(rows) => self.address_book.apply_own(rows, limit, append),
            Err(e) => {
                tracing::error!("receive_addresses (address book) failed: {e}");
                self.push_toast(if matches!(e, CoreError::WalletFileChanged) {
                    wallet_file_changed_toast()
                } else {
                    Toast {
                        kind: ToastKind::Error,
                        message: crate::i18n::tr("Failed to load your addresses").into_owned(),
                        sticky: false,
                    }
                });
            }
        }
        self.sync_address_book();
    }

    /// P6-X72: my row's label edit — the form opens with Receive's "Label"
    /// field (the address fixed). A negative index maps past the end and is
    /// a no-op (P5-B2-F1 F5).
    pub fn on_book_own_edit(&mut self, i: i32) {
        self.note_activity();
        self.address_book
            .begin_own_edit(usize::try_from(i).unwrap_or(usize::MAX));
        self.sync_address_book();
    }

    /// P6-X72: my row's copy icon — my full address to the clipboard
    /// ("My address copied" / "Copy failed").
    pub fn copy_book_own(&mut self, i: i32) {
        self.note_activity();
        let text = self
            .address_book
            .own_address(usize::try_from(i).unwrap_or(usize::MAX));
        self.write_clipboard(text, |result| VmResult::BookCopy { mine: true, result });
    }

    /// P6-X72: a contact row's copy icon — the contact's full address to the
    /// clipboard ("Contact address copied" / "Copy failed").
    pub fn copy_book_contact(&mut self, i: i32) {
        self.note_activity();
        let text = self
            .address_book
            .contact_address(usize::try_from(i).unwrap_or(usize::MAX));
        self.write_clipboard(text, |result| VmResult::BookCopy {
            mine: false,
            result,
        });
    }

    /// P6-X72: a book copy landed — the toast says whose address was copied.
    fn apply_book_copy(&mut self, mine: bool, result: Result<(), ClipboardError>) {
        match result {
            Ok(()) => self.push_toast(Toast {
                kind: ToastKind::Success,
                message: if mine {
                    crate::i18n::tr("My address copied").into_owned()
                } else {
                    crate::i18n::tr("Contact address copied").into_owned()
                },
                sticky: false,
            }),
            Err(e) => {
                tracing::error!("address book copy failed: {e}");
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message: crate::i18n::tr("Copy failed").into_owned(),
                    sticky: false,
                });
            }
        }
    }

    /// The "Add" button: open the add form (empty fields, errors clear).
    pub fn on_book_add(&mut self) {
        self.note_activity();
        self.address_book.begin_add();
        self.sync_address_book();
    }

    /// The name field changed: mirror it into the VM (its error clears as
    /// soon as a name exists).
    pub fn on_book_name_edited(&mut self, t: String) {
        self.note_activity();
        self.address_book.set_form_name(t);
        self.sync_address_book();
    }

    /// The address field changed: mirror it into the VM and validate it
    /// live against the wallet chain's params (the same check Send uses).
    pub fn on_book_address_edited(&mut self, t: String) {
        self.note_activity();
        self.address_book.set_form_address(t);
        self.sync_address_book();
    }

    /// The form's Save: validate name + address; a valid form issues the
    /// `set_label` write (the busy flag holds the buttons until it lands),
    /// an invalid one stays open with its error line(s) set.
    pub fn on_book_save(&mut self) {
        self.note_activity();
        let Some(write) = self.address_book.confirm_form() else {
            self.sync_address_book();
            return;
        };
        self.address_book.begin_write();
        self.sync_address_book();
        self.issue_book_write(write);
    }

    /// The form's Cancel: close without writing.
    pub fn on_book_cancel(&mut self) {
        self.note_activity();
        self.address_book.cancel_form();
        self.sync_address_book();
    }

    /// A row's Edit: open the form for it (the address is fixed — only the
    /// name changes). A negative index (a stale / synthetic row callback)
    /// maps past the end and is a no-op, like `use_book_contact` — never
    /// row 0 (P5-B2-F1 F5).
    pub fn on_book_edit(&mut self, i: i32) {
        self.note_activity();
        self.address_book
            .begin_edit(usize::try_from(i).unwrap_or(usize::MAX));
        self.sync_address_book();
    }

    /// A row's Delete: ask for confirmation first (P5-FX-025) — the write
    /// issues only when the question is accepted (the busy flag then holds
    /// until it lands; a failed write keeps the row — one toast). A
    /// negative index maps past the end and removes nothing (P5-B2-F1 F5).
    pub fn on_book_delete(&mut self, i: i32) {
        self.note_activity();
        if !self
            .address_book
            .request_delete(usize::try_from(i).unwrap_or(usize::MAX))
        {
            return; // out of range: nothing to delete
        }
        self.sync_address_book();
    }

    /// The confirmation's primary button (Delete / Replace): accept the
    /// pending question — the write issues now (busy until it lands).
    pub fn on_book_confirm_accept(&mut self) {
        self.note_activity();
        let Some(write) = self.address_book.accept_confirm() else {
            return; // no question open: nothing to accept
        };
        self.address_book.begin_write();
        self.sync_address_book();
        self.issue_book_write(write);
    }

    /// The confirmation's Cancel: drop the question (nothing is written;
    /// the form stays as it was).
    pub fn on_book_confirm_decline(&mut self) {
        self.note_activity();
        self.address_book.reject_confirm();
        self.sync_address_book();
    }

    /// The send screen was entered (P5-B2-F3): if a book contact was
    /// picked, its address pre-fills the form (the same validation as
    /// typing it) and the pick is used once; the rest of the draft stays
    /// as it was. No pick: nothing happens — PLAN §7.2 has no
    /// reset-on-entry, so a half-filled send survives a trip elsewhere.
    /// Without a bound form VM (tests that wire no send flow) the pick
    /// stays recorded for the reader.
    pub fn enter_send(&mut self) {
        // Entering Send (P5-FX-012 item 2): refresh the fiat price when
        // due — the form's fiat line (the spendable amount in the chosen
        // currency) rides the same fetch as Home's line.
        self.issue_price();
        // P6-V19b: the sheet's mode is read ahead of its Confirm.
        self.spend_sheet_opened();
        // P6-X76a: "Send a future" opens the form as a future send; every
        // other entry opens the plain form (back navigation onto the form,
        // from the sheet or the lock screen, is no entry and keeps it).
        let future = std::mem::take(&mut self.send_as_future);
        let Some(send_vm) = &self.send_vm else {
            return;
        };
        let mut g = send_vm.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = g.future_mode() != future;
        g.set_future_mode(future);
        if let Some(recipient) = self.send_recipient.take().map(|r| r.address) {
            g.apply_picked(&recipient);
            changed = true;
        }
        // No pick and no mode change: the draft stays untouched.
        if changed {
            send::sync(&self.app, &mut g);
        }
    }

    /// P6-X76a (the owner's rc.1 notes): the Futures page's "Send a future"
    /// opens Send as a future send (a forward push, as Home's Send: Back
    /// returns to Futures). The form says so and its review sheet opens
    /// with "Make this a Future" on ([`send::SendVm::set_future_mode`]).
    pub fn send_future(&mut self) {
        self.send_as_future = true;
        self.navigate(Screen::Send);
    }

    /// A row's Send — pick-for-Send (decision 2): record the contact as the
    /// Send screen's recipient and push the Send route — entering it
    /// pre-fills the form's address field from the pick (P5-B2-F2; the
    /// pick is used once). Out of range (a stale row index) is a no-op.
    pub fn use_book_contact(&mut self, i: i32) {
        self.note_activity();
        let idx = usize::try_from(i).unwrap_or(usize::MAX);
        let entries = self.address_book.entries();
        let Some(entry) = entries.get(idx) else {
            return;
        };
        self.send_recipient = Some(SendRecipient {
            address: entry.address.clone(),
            name: entry.label.clone(),
        });
        self.navigate(Screen::Send);
        self.sync_all();
    }

    /// The picked Send recipient (a copy out; the send card pre-fills its
    /// address field from it — P5-B2-2 decision 2).
    #[must_use]
    pub fn send_recipient(&self) -> Option<SendRecipient> {
        self.send_recipient.clone()
    }

    /// The tx detail's view model (the label edit's draft target — the node
    /// UI tests assert the write lands on the payee / receiving output,
    /// P5-FX-018).
    #[must_use]
    pub fn tx_detail(&self) -> &tx_detail::TxDetailVm {
        &self.tx_detail
    }

    /// Issue the `Core::address_book` load on the command thread; the rows
    /// land through [`VmResult::AddressBook`]. A `None` handle (node-less UI
    /// tests) issues nothing — those tests seed the book through
    /// [`Self::apply_address_book`] directly.
    fn issue_address_book(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.address_book()),
            move |res| {
                // A corrupt book panics on the command thread — the
                // transport error lands here as a typed failure.
                let _ = tx.send(VmResult::AddressBook(res));
            },
        );
    }

    /// The `Core::address_book` result landed (`VmResult::AddressBook`;
    /// node-less UI tests call this directly as their seed): the rows (book
    /// order), or one toast when the load failed (previous state stays).
    pub fn apply_address_book(&mut self, res: Result<Vec<(Address, String)>, CoreError>) {
        match res {
            Ok(rows) => self.address_book.apply_book(rows),
            Err(e) => {
                tracing::error!("address_book failed: {e}");
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message: crate::i18n::tr("Failed to load the address book").into_owned(),
                    sticky: false,
                });
            }
        }
        self.sync_address_book();
    }

    /// Issue a book `set_label` write on the command thread (the pending
    /// write's target + label — upsert or delete); the outcome lands
    /// through [`VmResult::BookWrite`]. A `None` handle (node-less UI
    /// tests) cannot run the write — a typed failure lands instead (the
    /// screen keeps its state and toasts).
    fn issue_book_write(&mut self, write: BookWrite) {
        let Some(h) = self.handle.clone() else {
            let _ = self
                .results_tx
                .send(VmResult::BookWrite(Err(CoreError::NotStarted)));
            return;
        };
        let tx = self.results_tx.clone();
        // P6-BOOK-1 contract change: `set_label` takes the replace flag;
        // the book screen passes it as `true` for now (the ask-first
        // confirm lands with the book screen rework, P6-BOOK-2).
        h.call(
            move |core, rt| {
                rt.block_on(core.set_label(write.address.clone(), write.label.clone(), true))
            },
            move |res| {
                let _ = tx.send(VmResult::BookWrite(flatten_result(res)));
            },
        );
    }

    /// A book `set_label` result landed (`VmResult::BookWrite`; node-less UI
    /// tests call this directly): apply it to the VM — `Ok` updates the
    /// rows (a book write is a local DB change and Core emits no event for
    /// it, so the VM updates them itself), `Err` keeps everything and
    /// toasts.
    pub fn apply_book_write(&mut self, res: Result<(), CoreError>) {
        if res.is_err() {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr("Could not save the contact").into_owned(),
                sticky: false,
            });
        }
        self.address_book.apply_write_result(res);
        self.sync_address_book();
    }

    // ── Tx detail label edit (P5-B2-2 decision 1) ────────────────────────────

    /// The detail's "Edit label" button (P5-B1-3 left the line read-only):
    /// open the edit prefilled with the current label, targeting the tx's
    /// label address (P5-FX-018: a sent tx's payee, a received tx's
    /// receiving output). No-op without one (the button is hidden then).
    pub fn on_tx_label_edit_requested(&mut self) {
        self.note_activity();
        self.tx_detail.begin_label_edit();
        self.sync_tx_detail();
    }

    /// The label edit field changed: mirror the text into the draft (Save
    /// reads it back through `label_draft`).
    pub fn on_tx_label_text(&mut self, t: String) {
        self.note_activity();
        self.tx_detail.set_label_text(t);
        self.sync_tx_detail();
    }

    /// The label edit's Save: issue `Core::set_label` for the draft — an
    /// empty name clears the label (`None`). No pending edit is a no-op;
    /// a `None` handle (node-less UI tests) reports a typed failure (the
    /// edit stays open for a retry and toasts).
    pub fn on_tx_label_save(&mut self) {
        self.note_activity();
        let Some(draft) = self.tx_detail.label_draft() else {
            return;
        };
        let label = if draft.name.trim().is_empty() {
            None
        } else {
            Some(draft.name.trim().to_string())
        };
        let address = draft.address.clone();
        let Some(h) = self.handle.clone() else {
            let _ = self.results_tx.send(VmResult::TxLabel {
                result: Err(CoreError::NotStarted),
            });
            return;
        };
        // Two `move` closures share the write: the Core call gets its own
        // copies, the result callback carries only the outcome (P5-FX-018 —
        // the re-read, not the written pair, refreshes the UI).
        let w_address = address.clone();
        let w_label = label.clone();
        let tx = self.results_tx.clone();
        // P6-BOOK-1 contract change: the replace flag. The tx-detail edit
        // keeps its pre-BOOK-2 silent-upsert behaviour (`true`); the
        // ask-first flow lands with P6-BOOK-2.
        h.call(
            move |core, rt| rt.block_on(core.set_label(w_address, w_label, true)),
            move |res| {
                let _ = tx.send(VmResult::TxLabel {
                    result: flatten_result(res),
                });
            },
        );
    }

    // ── Assets screen (P5-A4-1, PLAN §7.2/§6.8) ─────────────────────────────

    /// The screen was entered: fetch the held balances plus each asset's
    /// metadata source and sync. Idempotent — a re-entry refetches (local
    /// wallet queries, never network).
    pub fn enter_assets(&mut self) {
        self.issue_assets();
        self.sync_assets();
    }

    /// Apply the assets result (the `VmResult::Assets` path; the node-less
    /// UI tests call this directly as their seed): the held balances plus
    /// each asset's cached metadata source.
    pub fn apply_assets(
        &mut self,
        balances: Vec<AssetBalance>,
        sources: std::collections::HashMap<String, MetaSource>,
    ) {
        self.assets.set_assets(balances, sources);
        if self.route() == Screen::Assets {
            self.sync_assets();
        }
    }

    /// P6-X144: the page's "Recent activity" landed (the
    /// `VmResult::Assets` path; the node-less UI tests seed this directly):
    /// this wallet's newest asset transactions (newest first) plus the tip
    /// height at the read — the rows' confirmation-count reference.
    pub fn apply_recent_assets(&mut self, recent: Vec<TxDetail>, tip: u32) {
        self.assets.set_recent(recent, Some(tip));
        if self.route() == Screen::Assets {
            self.sync_assets();
        }
    }

    /// P6-AS10: the assets this wallet owns (the node-less UI tests' seed;
    /// the app's come with [`VmResult::Assets`]).
    pub fn apply_owned_assets(&mut self, owned: Vec<asset_mint::OwnedRow>) {
        self.assets.set_owned(owned);
        match self.route() {
            Screen::Assets => self.sync_assets(),
            Screen::AssetDetail => self.sync_asset_detail(),
            _ => {}
        }
    }

    /// An assets `Core` call died on the command thread (the
    /// `VmResult::AssetsError` path; the node-less UI tests call this
    /// directly): the screen keeps its last rows; one toast.
    pub fn apply_assets_error(&mut self) {
        self.push_toast(Toast {
            kind: ToastKind::Error,
            message: crate::i18n::tr("Failed to load assets").into_owned(),
            sticky: false,
        });
    }

    /// An asset row was tapped: select the asset and open the detail screen
    /// (the data is already in the VM — no fetch; an id the held list does
    /// not know renders the detail's empty state). The IPFS preview starts
    /// at the same time (P5-A4-2, Fable 042): when a fetch is due (first
    /// open / repeat open not yet settled) and a door is bound, it goes out
    /// on the command thread — the result lands through
    /// [`VmResult::AssetPreview`]. A node-less test (no door) keeps the
    /// detail; its rows stay seeded through [`Self::apply_assets`].
    pub fn open_asset_detail(&mut self, asset_id: String) {
        self.note_activity();
        self.assets.open_detail(&asset_id);
        self.router.navigate(Screen::AssetDetail);
        let due = self.assets.begin_preview(&asset_id);
        if due && let Some(door) = self.preview_door.clone() {
            let tx = self.results_tx.clone();
            let id = asset_id.clone();
            door.asset_preview(
                id.clone(),
                Box::new(move |outcome| {
                    let _ = tx.send(VmResult::AssetPreview {
                        asset_id: id,
                        outcome,
                    });
                }),
            );
        }
        self.sync_all();
    }

    /// Bind the shared review VM for the asset send flow (P5-A4-1b):
    /// `main` calls this after `wire_send` (the same review VM the send
    /// flow uses) so the `VmResult::AssetDraft` pump path can open the
    /// sheet on its arrival.
    pub fn set_asset_review(&mut self, review: Arc<Mutex<send::ReviewVm>>) {
        self.asset_review = Some(review);
    }

    /// Bind the send form VM (P5-B2-F2): `wire_send` calls this after
    /// creating the form so the enter hook ([`Self::enter_send`]) can apply
    /// a picked contact to it (the draft otherwise stays — P5-B2-F3).
    pub fn set_send_vm(&mut self, vm: Arc<Mutex<send::SendVm>>) {
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_first_scan(self.first_scan);
        self.send_vm = Some(vm);
    }

    /// Bind the asset-preview door (P5-A4-2): `main` calls this with the
    /// process `CoreHandle` door (`assets::AssetCoreDoor`) so a row open
    /// issues the preview fetch (the settings gate, the consent and the
    /// decode run on the Core runtime thread); the headless UI and live
    /// tests inject a fake door and drive its callbacks by hand.
    pub fn set_preview_door(&mut self, door: Arc<dyn assets::PreviewDoor>) {
        self.preview_door = Some(door);
    }

    /// A clone of the result channel's sender (P5-A4-1b): the asset send's
    /// door callback fires on the command thread and posts its result here
    /// — the same path every other `Core` call result takes.
    #[must_use]
    pub fn results_sender(&self) -> mpsc::Sender<VmResult> {
        self.results_tx.clone()
    }

    /// Install the Save/Open dialogs (P6-V48): `bootstrap` installs
    /// [`file_dialog::RfdDialog`]; the tests a [`file_dialog::ScriptedDialog`].
    pub fn set_file_dialog(&mut self, dialog: Box<dyn file_dialog::FileDialog>) {
        self.file_dialog = dialog;
    }

    /// Apply a `Core::draft_asset_send` result (P5-A4-1b, the
    /// `VmResult::AssetDraft` path; the headless UI tests call this
    /// directly): success opens the shared review sheet (route 10, the
    /// same sheet + confirm path as the send flow); a failure toasts and
    /// unfreezes the form.
    ///
    /// The success also pushes `SendReview` onto the ROUTER stack: this
    /// result arrives through the pump (the door's command-thread closure
    /// posts it on the result channel — an `Rc<AppVm>` is not `Send`), and
    /// the `sync_all` that follows every pump writes the route from
    /// `router.current()` — without the push, it would write the asset
    /// detail (13) straight over the sheet. The sheet's close paths keep
    /// the stack in line (`review_sheet_cancelled` / `review_sheet_closed`).
    pub fn apply_asset_draft(&mut self, res: Result<Draft, CoreError>) {
        // P6-X31-d1 (C2): the asset form's draft is no longer out.
        self.asset_draft_out = false;
        let Some(r) = &self.asset_review else {
            // No review VM bound (bootstrap order): unfreeze the form and
            // surface the result as a toast.
            self.assets.end_send();
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr("Send wiring missing").into_owned(),
                sticky: false,
            });
            return;
        };
        let opened = res.is_ok();
        let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
        // P6-X31-R (C1): a draft the sheet did not ask for, or cannot take,
        // is dropped (Core's draft expires unused): no route, no
        // `set_draft`. The shared sheet has left the asset send's context (a plain
        // Next came after this Send, or the sheet was cancelled), its
        // Confirm is out, a rebuild is out, or a send left while it ran is
        // still out. Applied, it would replace the draft under a running
        // Confirm, turn Confirm back on, and a "Wrong password" for the
        // first send would have the retyped password sign this one. Only
        // the asset form's own guard ends (C2: not while a left send is
        // out); the sheet is not cancelled (that would clear its
        // `confirming`). P6-X54 (a5 Fable F2, T6b): the user left the asset
        // detail before the draft landed (Back to Assets, Home): the sheet
        // opens only over its form.
        if opened
            && (rg.asset_request().is_none()
                || rg.confirming()
                || rg.building()
                || self.left_while_sending
                || self.router.current() != Screen::AssetDetail)
        {
            drop(rg);
            if !self.left_while_sending {
                self.assets.end_send();
            }
            self.sections.assets.dirty = true;
            return;
        }
        if opened {
            self.router.navigate(Screen::SendReview);
        }
        assets::apply_asset_draft(&self.app, &mut self.assets, &mut rg, res);
        drop(rg);
        if opened {
            self.spend_sheet_opened(); // P6-V19b
        } else if self.left_while_sending {
            // P6-X31-R (C2): a failed late draft (`WalletLocked` after a
            // lock is the usual one) keeps its toast, but the form stays
            // frozen while a left send is out: that send's result
            // (`ConfirmLanded`) unfreezes it.
            self.assets.begin_send();
            self.sections.assets.dirty = true;
            self.sync_asset_detail();
        }
    }

    /// P6-AS10: apply a `Core::draft_asset_mint` result (the
    /// `VmResult::MintDraft` path), by [`Self::apply_asset_draft`]'s rules:
    /// the sheet opens only over the page whose Mint asked for it, and never
    /// over another sheet's work; a refusal shows on that page, or as a
    /// toast when it is gone.
    pub fn apply_mint_draft(&mut self, asset_id: &str, res: Result<AssetMintDraft, CoreError>) {
        self.asset_draft_out = false; // P6-X31-d1 (C2)
        let Some(r) = self.asset_review.clone() else {
            self.assets.end_send();
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr("Send wiring missing").into_owned(),
                sticky: false,
            });
            return;
        };
        let page_shown = self.router.current() == Screen::AssetDetail
            && self.assets.selected() == Some(asset_id);
        let opened = res.is_ok();
        let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
        if opened
            && (rg.issue_asset_id() != Some(asset_id)
                || rg.confirming()
                || rg.building()
                || self.left_while_sending
                || !page_shown)
        {
            // P6-AS9b: the press's context goes with its draft (not a sheet
            // that holds a draft: that one is another press's).
            if !rg.has_draft() {
                rg.drop_issue(asset_id);
            }
            drop(rg);
            if !self.left_while_sending {
                self.assets.end_send();
            }
            self.sections.assets.dirty = true;
            return;
        }
        if opened {
            self.router.navigate(Screen::SendReview);
        }
        asset_mint::apply_mint_draft(
            &self.app,
            &mut self.assets,
            &mut rg,
            asset_id,
            page_shown,
            res,
        );
        drop(rg);
        if opened {
            self.spend_sheet_opened(); // P6-V19b
        } else {
            if self.left_while_sending {
                // P6-X31-R (C2): the left send's result unfreezes the form.
                self.assets.begin_send();
            }
            self.sections.assets.dirty = true;
            self.sync_asset_detail();
        }
    }

    /// Apply an asset preview pipeline result (P5-A4-2, Fable 042; the
    /// `VmResult::AssetPreview` path; the headless UI tests call this
    /// directly): the selected asset's preview state — a result for a
    /// non-selected asset is dropped (a stale fetch). The detail screen
    /// re-syncs while it is shown.
    pub fn apply_asset_preview(&mut self, asset_id: String, outcome: assets::PreviewOutcome) {
        self.assets.apply_preview(asset_id, outcome);
        if self.route() == Screen::AssetDetail {
            self.sync_asset_detail();
        }
    }

    /// Apply a user-requested "Verify this asset" resolve result (P5-FX-024b,
    /// Fable 024 item 2; the `VmResult::AssetVerify` path; the headless UI
    /// tests call this directly): a Verified row closes the sheet, flips
    /// the source and unblocks Send; anything else keeps the sheet up in
    /// the failed state — sending stays disabled until the metadata is
    /// verified (PLAN §6.8). The row badge re-syncs with it.
    pub fn apply_asset_verify(&mut self, asset_id: String, outcome: assets::ResolveOutcome) {
        self.assets.apply_verify_result(&asset_id, outcome);
        self.sync_assets();
        if self.route() == Screen::AssetDetail {
            self.sync_asset_detail();
        }
    }

    /// A shared review sheet was CANCELLED (P5-A4-1b): the route already
    /// went back (the send form — 9 — or the asset detail — 13 —); if the
    /// asset sheet owns the router top, pop it so a later result pump
    /// doesn't write the sheet route (10) back. The plain-flow sheet never
    /// touches the router (it opens outside the pump): the guard no-ops.
    pub fn review_sheet_cancelled(&mut self) {
        if self.router.current() == Screen::SendReview {
            let _ = self.router.go_back();
        }
    }

    /// An ASSET sheet's confirm closed it (P5-A4-1b): sent, or a failure the
    /// sheet does not keep (P6-X07: never a wrong password or code, or the
    /// window shut — `send::keeps_sheet_open`; the sheet stays for those).
    /// Bring the router top to Home so a later result pump doesn't write
    /// the sheet route (10) back. The plain-flow sheet never pushes
    /// SendReview: the guard no-ops there.
    pub fn review_sheet_closed(&mut self) {
        if self.router.current() == Screen::SendReview {
            self.router.navigate(Screen::Home);
        }
        // P6-AS10: a sent asset sheet is done with — its context would keep
        // Tools' review waiting ("busy with another send") until the next
        // plain send.
        if let Some(r) = &self.asset_review {
            let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
            if rg.is_asset() && rg.sent() {
                rg.cancel();
                send::sync_review(&self.app, &mut rg);
            }
        }
        // The asset sheet's confirm lands on Home (P5-FX-012 items 1–2):
        // re-seed its rows (the confirm changed the ledger) and refresh
        // the price when due.
        self.enter_home();
    }

    /// A send sheet opened through the result channel (P5-FX-010): the
    /// router pushes the sheet route on top of the form's (route 10 — the
    /// plain review — or 11 — the future review), so this pump's
    /// `sync_all` writes the sheet route instead of the form's, and a
    /// later Escape / cancel can pop back to it.
    ///
    /// P6-X31: a sheet route already on top (the plain review a "Build
    /// future send" rebuilt) is REPLACED, not stacked on. Stacked, one
    /// Cancel or Escape on the future sheet popped back to an empty plain
    /// sheet (its draft gone), and the second cleanup from there found
    /// `confirming` already cleared.
    pub fn send_sheet_opened(&mut self, future: bool) {
        if matches!(
            self.router.current(),
            Screen::SendReview | Screen::SendReviewFuture
        ) {
            let _ = self.router.go_back();
        }
        self.router.navigate(if future {
            Screen::SendReviewFuture
        } else {
            Screen::SendReview
        });
        // P6-V19b: the sheet opens in Core's mode (row / code / password).
        self.spend_sheet_opened();
    }

    /// A send sheet closed (P5-FX-010): its cancel, an Escape on it, or a
    /// non-password confirm error. If the router top is a sheet route,
    /// pop it (back to the form's route), and drop the sheet's transient
    /// state — the form KEEPS its values behind the sheet, and the form's
    /// in-flight guard clears so Next works again.
    ///
    /// P6-X21 (delta review a2 F1): a sheet whose Confirm is still in flight
    /// (a lock, Home, Escape) is not a cancelled draft. Core still holds
    /// that send (its inputs are recorded spent), so a second Confirm from
    /// the form would pick other coins and pay twice. The sheet goes, but
    /// BOTH send forms stay frozen until the confirm lands
    /// ([`VmResult::ConfirmLanded`]); the plain form's guard is ended by the
    /// confirm's own result path (`send::land_confirm`).
    pub fn send_sheet_cancelled(&mut self) {
        self.sheet_cancels += 1;
        let sheet = matches!(
            self.router.current(),
            Screen::SendReview | Screen::SendReviewFuture
        );
        if sheet {
            let _ = self.router.go_back();
            // P6-AS9b: the sheet's asset may have moved meanwhile (its mint
            // is out, its first block came): read it again.
            if matches!(self.router.current(), Screen::Assets | Screen::AssetDetail) {
                self.issue_assets();
            }
        }
        let mut sending = false;
        if let Some(r) = &self.asset_review {
            let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
            sending = rg.confirming();
            let issue = rg.issue().is_some();
            rg.cancel();
            if issue {
                // P6-AS10: a mint's title and rows never stay behind the
                // closed sheet (the Cancel button clears them itself).
                send::sync_review(&self.app, &mut rg);
            }
        }
        if sending {
            self.left_while_sending = true;
            // P6-X31-d1 (C2): read before `begin_send` (the form unfreezes
            // when its draft lands, so "in flight" here is a draft out).
            self.asset_draft_out = self.assets.in_flight();
            self.assets.begin_send();
            self.sections.assets.dirty = true;
        }
        if let Some(send_vm) = &self.send_vm {
            let mut sg = send_vm.lock().unwrap_or_else(|p| p.into_inner());
            if sending {
                sg.hold_for_left_send(); // P6-X31-R (C2)
            } else if !self.left_while_sending {
                // P6-X31 (fix-check a2 GPT F2): a later sheet cleanup finds
                // `confirming` already cleared by the first one. While the
                // left send is still out its result ends the guards
                // (`land_confirm`, then `ConfirmLanded`), never a cleanup.
                sg.end_draft();
            }
        }
    }

    /// P6-X31: the shared review sheet holds a rebuilt future draft (the
    /// future sheet's route opens only over that draft).
    fn review_holds_future_draft(&self) -> bool {
        self.asset_review.as_ref().is_some_and(|r| {
            let rg = r.lock().unwrap_or_else(|p| p.into_inner());
            rg.has_draft() && rg.is_future()
        })
    }

    /// P6-X21: a confirm landed ([`VmResult::ConfirmLanded`]). When its
    /// sheet had been left while it ran, the forms unfreeze, and a refusal
    /// the sheet would have shown (a wrong password or code, the window
    /// shut) becomes a toast, since no sheet is there to show it.
    ///
    /// P6-X31 (fix-check a2 Fable F2): with the lock screen up the refusal
    /// waits for the unlock ([`Self::refusal_while_locked`], as a success's
    /// "Sent …" waits in `sent_while_locked`): a red "Wrong password" over
    /// the lock screen read as a failed unlock. The forms unfreeze at once
    /// either way.
    fn confirm_landed(&mut self, refusal: Option<String>) {
        if !std::mem::take(&mut self.left_while_sending) {
            return;
        }
        // P6-X31-d1 (C2): the asset form's own draft is still out; its
        // result frees the form (`apply_asset_draft`, or
        // `drop_late_asset_draft` behind the lock screen).
        if !self.asset_draft_out {
            self.assets.end_send();
        }
        self.sections.assets.dirty = true;
        if let Some(message) = refusal {
            if self.lock_screen_up() {
                self.refusal_while_locked = Some(message);
            } else {
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message,
                    sticky: false,
                });
            }
        }
    }

    /// P6-X13 item 1: the data folder a Save may not write into — gui.toml's
    /// (set at start by [`Self::apply_gui_config`]), else the default
    /// resolution `main` uses (`config::resolve_data_dir`). `None` (it can't
    /// be resolved) refuses every Save ([`file_dialog::in_data_folder`]).
    fn save_guard_dir(&self) -> Option<std::path::PathBuf> {
        self.data_dir
            .clone()
            .or_else(|| crate::config::resolve_data_dir().ok())
    }

    /// P6-X04 (finding 119): the lock screen (or the lost-authenticator
    /// form on top of it) covers the app. Results that would change the
    /// route are held or dropped while this is true; only an unlock takes
    /// the lock screen away.
    fn lock_screen_up(&self) -> bool {
        matches!(self.router.current(), Screen::Lock | Screen::LockReset)
    }

    /// P6-X21 (delta review a5 F3): an asset draft landed behind the lock
    /// screen. No route change (the review sheet would cover the lock
    /// screen); the asset context the Send press recorded on the review VM
    /// goes and the asset form unfreezes, so Send works after the unlock.
    /// The plain form is not touched (its own guard may be holding a send).
    ///
    /// P6-X31 (fix-check a2 GPT F2): while a send left by the lock is still
    /// out (`left_while_sending`), the asset form stays frozen: that send's
    /// [`VmResult::ConfirmLanded`] unfreezes it, not this late draft.
    fn drop_late_asset_draft(&mut self) {
        self.asset_draft_out = false; // P6-X31-d1 (C2)
        if let Some(r) = &self.asset_review {
            r.lock().unwrap_or_else(|p| p.into_inner()).cancel();
        }
        if !self.left_while_sending {
            self.assets.end_send();
        }
        self.sections.assets.dirty = true;
    }

    /// P6-X04 (finding 119): a draft landed behind the lock screen. No
    /// route change; the sheet's draft is dropped and the form's in-flight
    /// guard clears, so Next works again after the unlock.
    ///
    /// P6-X31 (fix-check a2 Fable F1 / GPT F2): not while a send left by
    /// the lock is still out — its result ends the guard (`land_confirm`).
    fn drop_late_send_sheet(&mut self) {
        if let Some(r) = &self.asset_review {
            r.lock().unwrap_or_else(|p| p.into_inner()).cancel();
        }
        if !self.left_while_sending
            && let Some(send_vm) = &self.send_vm
        {
            send_vm
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .end_draft();
        }
    }

    /// A send confirmed (P5-FX-010): the completed flow leaves the form's
    /// route behind — the stack resets to `[Home]` and Home re-seeds (the
    /// broadcast changed the ledger). The "Sent …" toast is queued by the
    /// result handler that calls this.
    ///
    /// P6-X54 (a5 Gemini F1): the user may have left the sheet while the
    /// broadcast ran. A label typed on Receive is saved first (the reset
    /// skips `navigate`'s save), and the route change wipes the left
    /// screen's secrets (`wipe_left_route_secrets`, words included).
    pub fn send_confirmed(&mut self) {
        self.commit_receive_label_on_leave();
        self.router.reset_root(Screen::Home);
        self.enter_home();
    }

    /// P6-X31-d1 (tests): the asset form's Send guard (its draft is out,
    /// or a send left on its sheet holds it). The detail's `send-busy` is
    /// written only while the detail is shown; this reads the guard itself.
    #[must_use]
    pub fn asset_send_in_flight(&self) -> bool {
        self.assets.in_flight()
    }

    /// The back-stack depth (P5-FX-010 tests): how many screens sit under
    /// the current route.
    #[must_use]
    pub fn route_depth(&self) -> usize {
        self.router.depth()
    }

    /// An assets fetch landed, rows or error (P6-FSHOTS-F1a): the next one may
    /// go out, and a refresh asked for meanwhile goes out now.
    fn assets_fetch_landed(&mut self) {
        self.assets_in_flight = false;
        if std::mem::take(&mut self.assets_stale) {
            self.issue_assets();
        }
    }

    /// Issue the assets fetch on the command thread; the result lands
    /// through [`VmResult::Assets`]. A `None` handle (node-less UI tests)
    /// issues nothing — those tests seed rows through [`Self::apply_assets`].
    ///
    /// One fetch at a time (P6-FSHOTS-F1a): a refresh asked for while one is
    /// in flight only marks the rows stale, and [`Self::assets_fetch_landed`]
    /// sends one more. A scan's flush stream on an open Assets screen never
    /// queues fetches on the command thread.
    fn issue_assets(&mut self) {
        self.assets_refreshes += 1;
        let Some(h) = self.handle.clone() else {
            return;
        };
        if self.assets_in_flight {
            self.assets_stale = true;
            return;
        }
        self.assets_in_flight = true;
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                // P6-AS10: the owned assets first (the query writes the
                // verified metadata row of one that is now in a block).
                let owned = asset_mint::fetch_owned(core, rt);
                let balances = rt.block_on(core.assets());
                // Each asset's cached metadata source (P4-A3): absent = no
                // resolved row → the row shows the short id and raw units.
                let mut sources = std::collections::HashMap::new();
                let ids = balances
                    .iter()
                    .map(|b| &b.asset_id)
                    .chain(owned.iter().flatten().map(|o| &o.asset.asset_id));
                for id in ids {
                    if let Some(s) = rt.block_on(core.asset_meta_source(id)) {
                        sources.insert(id.clone(), s);
                    }
                }
                // P6-X144: the page's "Recent activity" — this wallet's
                // five newest asset transactions (newest first), read on
                // the same call as the held assets (no second round trip).
                let recent = rt
                    .block_on(core.recent_assets(assets::RECENT_LIMIT as u32))
                    .unwrap_or_else(|e| {
                        // The held list still renders; only this page's
                        // section stays empty (the Home history degrades
                        // the same way).
                        tracing::warn!(%e, "recent assets read failed — section stays empty");
                        Vec::new()
                    });
                // The tip height at the read (`snapshot` is the cheap cached
                // read — sync, no runtime hop): the rows' badge
                // confirmation-count reference.
                let tip = core.snapshot().tip_height;
                (balances, sources, owned, recent, tip)
            },
            move |res| match res {
                Ok((balances, sources, owned, recent, tip)) => {
                    let _ = tx.send(VmResult::Assets {
                        balances,
                        sources,
                        owned,
                        recent,
                        tip,
                    });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::AssetsError);
                }
            },
        );
    }

    /// The label edit's Cancel: close without writing (the read-only line
    /// returns with the unchanged label).
    pub fn on_tx_label_cancel(&mut self) {
        self.note_activity();
        self.tx_detail.cancel_label_edit();
        self.sync_tx_detail();
    }

    /// A `set_label` result for the detail's label edit landed
    /// (`VmResult::TxLabel`; node-less UI tests call this directly):
    /// `Ok` closes the edit and RE-READS the labelled tx from Core — the
    /// detail (if open) and the first page of every view with loaded rows
    /// (P5-FX-018: a label write emits no event, and Core resolves a
    /// row's label from its outputs, so the UI never shows a label Core
    /// wouldn't return — no optimistic in-place patch); `Err` keeps the
    /// edit open for a retry and toasts.
    pub fn apply_tx_label(&mut self, result: Result<(), CoreError>) {
        self.sections.tx_detail.dirty = true;
        match result {
            Ok(()) => {
                self.tx_detail.finish_label_edit(true);
                // Re-read: the opened detail (if any), then the first page
                // of every view with loaded rows (issue_history_refresh
                // dedupes).
                if let Some(txid) = self.shown_txid() {
                    self.load_tx_detail(txid);
                }
                self.issue_history_refresh();
            }
            Err(_) => {
                // The edit stays open for the retry.
                self.tx_detail.finish_label_edit(false);
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message: crate::i18n::tr("Could not save the label").into_owned(),
                    sticky: false,
                });
            }
        }
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
    }

    /// The txid currently shown on the detail screen (the label write's
    /// activity-row target; `None` = nothing loaded).
    fn shown_txid(&self) -> Option<Txid> {
        self.tx_detail.txid()
    }

    /// Write the `Receive` global from the receive VM (P5-B2-1): the address
    /// line, the QR symbol, the hint and the busy flag — only while its
    /// screen is shown (like activity).
    fn sync_receive(&mut self) {
        if self.route() == Screen::Receive {
            receive::sync_to_global(&self.app, &self.receive);
        }
    }

    /// Write the `AddressBook` global from the book VM (P5-B2-2): the rows,
    /// the form mirrors and the busy flag — only while its screen is shown
    /// (like activity).
    fn sync_address_book(&mut self) {
        if self.route() == Screen::AddressBook {
            address_book::sync_to_global(&self.app, &self.address_book);
        }
    }

    /// Write the `Assets` global from the assets VM (P5-A4-1): the rows
    /// model and the first-sight note (only while its screen is shown).
    /// P6-X144: plus the page's "Recent activity" rows (the badge and the
    /// relative times need the now, like the other pages' rows).
    fn sync_assets(&mut self) {
        assets::sync_to_global(&self.app, &mut self.assets, home::unix_now());
    }

    /// Write the `OnboardingRestore` global (P5-A2-2; split out of
    /// `sync_all` by P6-X60 so `handle_flush` can write the shown
    /// screen's lines when a `Sync` lands — the tick calls `sync_all`
    /// only when a Core result arrives, so the line froze at its first
    /// value).
    fn sync_onboarding_restore(&mut self) {
        self.sections.onboarding_restore.dirty = false;
        self.sections.onboarding_restore.writes += 1;
        let o = self.app.global::<OnboardingRestoreGlobal>();
        let or_ = &self.onboarding_restore;
        o.set_step(match or_.step() {
            onboarding_restore::Step::Form => 0,
            onboarding_restore::Step::Restoring => 1,
            onboarding_restore::Step::Done => 2,
        });
        o.set_name_error(crate::i18n::tr_dyn(or_.name_error()).into());
        o.set_password_error(crate::i18n::tr_dyn(or_.password_error()).into());
        o.set_checks(or_.checklist().to_ui());
        o.set_confirm_error(or_.confirm_error().into());
        o.set_word_error(or_.word_error().into());
        o.set_word_counter(or_.word_counter().into());
        o.set_word_count_sel(i32::try_from(or_.word_count_sel()).unwrap_or(12));
        o.set_birthday_sel(or_.birthday_sel());
        // The D3 cost hint (P5-FX-004b, the owner D3): shown only while
        // "I don't know" is selected — a full-history scan is costly, so
        // the choice must be informed.
        o.set_birthday_hint(or_.birthday_hint().as_ref().into());
        // P6-V41b (finding 069 item 7): the month list is constant for
        // the month — built once per month, not on every pass (each new
        // model made Slint re-create the list's rows).
        if self.restore_months_for != Some(or_.now()) {
            self.restore_months_for = Some(or_.now());
            self.restore_months_builds += 1;
            let months: Vec<SharedString> = or_
                .month_labels()
                .into_iter()
                .map(SharedString::from)
                .collect();
            o.set_months(slint::ModelRc::from(months.as_slice()));
        }
        o.set_mode_sel(match or_.mode() {
            onboarding_restore::Mode::Private => 0,
            onboarding_restore::Mode::Fast => 1,
        });
        o.set_restore_in_flight(or_.restore_in_flight());
        o.set_error(or_.error().into());
        o.set_progress(or_.progress().into());
        // P6-UI2g: the restoring step's lines (the title is also
        // `progress` above; the rest fill the centred block).
        o.set_progress_title(or_.progress_title().into());
        o.set_bar_fraction(or_.bar_fraction() as f32);
        o.set_bar_visible(or_.bar_visible());
        o.set_blocks_line(or_.blocks_line().into());
        o.set_eta_line(or_.eta_line().into());
        o.set_peers_line(or_.peers_line().into());
        // P6-X63b: the step list and the fallback line.
        o.set_steps(scan_step_model(&or_.step_rows()));
        o.set_note_line(crate::i18n::tr(or_.note_line()).as_ref().into());
        o.set_created(or_.created());
    }

    /// Write the `OnboardingImport` global (P5-A2-3; split out of
    /// `sync_all` by P6-X60, as [`Self::sync_onboarding_restore`]): the
    /// importing step shows the restore screen's line-set.
    fn sync_onboarding_import(&mut self) {
        self.sections.onboarding_import.dirty = false;
        self.sections.onboarding_import.writes += 1;
        let o = self.app.global::<OnboardingImportGlobal>();
        let oi = &self.onboarding_import;
        o.set_step(oi.step().discriminant());
        o.set_name_error(crate::i18n::tr_dyn(oi.name_error()).into());
        o.set_password_error(crate::i18n::tr_dyn(oi.password_error()).into());
        o.set_checks(oi.checklist().to_ui());
        o.set_confirm_error(oi.confirm_error().into());
        o.set_source_sel(oi.source_sel().discriminant());
        o.set_source_error(oi.source_error().into());
        // P7-S3: the restore form's month picker (WIF / xpub only — a dump
        // file brings its own dates): the selection, the D3 cost hint (a
        // Private-mode fact, empty otherwise) and the month list (built
        // once per month, P6-V41b's rule).
        o.set_birthday_sel(oi.birthday_sel());
        o.set_birthday_hint(oi.birthday_hint().as_ref().into());
        if self.import_months_for != Some(oi.now()) {
            self.import_months_for = Some(oi.now());
            let months: Vec<SharedString> = oi
                .month_labels()
                .into_iter()
                .map(SharedString::from)
                .collect();
            o.set_months(slint::ModelRc::from(months.as_slice()));
        }
        // P6-X135: the field's sentence landed — the form scrolls to it and
        // focuses it (P6-X121's first-field-in-error path).
        o.set_source_focus_seq(oi.source_focus_seq());
        // P6-X145: the dump dialog's lock (the button and the field), the
        // choice sequence (a chosen file moves the focus to the form's next
        // field) and the placeholder set from Rust (Windows vs Linux, not
        // translated).
        o.set_choose_busy(oi.choose_busy());
        o.set_dump_choice_seq(oi.dump_choice_seq());
        // P6-X165: the picked file's name (the read-only line under the
        // Choose button; the typed field is gone — the dialog is the only
        // way in). Derived from `dump-path` (the single source of truth):
        // its last path component; empty until the answer lands.
        let path = o.get_dump_path().to_string();
        let file_name = std::path::Path::new(&path)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        o.set_dump_file_name(file_name.into());
        o.set_dump_placeholder(onboarding_import::OnboardingImportVm::dump_placeholder().into());
        // P7-W3: the wallet file's placeholder (the dump's twin, set from
        // Rust) and its password field's error and focus sequence (the
        // wrong-password / needs-password refusals land there).
        o.set_dat_placeholder(onboarding_import::OnboardingImportVm::dat_placeholder().into());
        o.set_dat_password_error(oi.dat_password_error().into());
        o.set_dat_pw_focus_seq(oi.dat_pw_focus_seq());
        // P6-X148: keep the Core password, or a new one.
        o.set_dat_keep(oi.dat_keep());
        o.set_dat_keep_ok(oi.dat_rule_ok());
        o.set_dat_weak(oi.dat_weak());
        o.set_import_in_flight(oi.import_in_flight());
        o.set_error(oi.error().into());
        o.set_progress(oi.progress().into());
        // P6-X60: the restore screen's line-set (P6-UI2g) on the importing
        // step — the phase title, the bar, the blocks / ETA / peers lines.
        o.set_progress_title(oi.progress().into());
        o.set_bar_fraction(oi.bar_fraction() as f32);
        o.set_bar_visible(oi.bar_visible());
        o.set_blocks_line(oi.blocks_line().into());
        o.set_eta_line(oi.eta_line().into());
        o.set_peers_line(oi.peers_line().into());
        // P6-X63b: the mode cards, the step list and the fallback line.
        o.set_mode_sel(match oi.mode() {
            onboarding_restore::Mode::Private => 0,
            onboarding_restore::Mode::Fast => 1,
        });
        o.set_steps(scan_step_model(&oi.step_rows()));
        o.set_note_line(crate::i18n::tr(oi.note_line()).as_ref().into());
        o.set_created(oi.created());
        // P5-FX-021: the xpub placeholder (chain-derived).
        o.set_xpub_hint(oi.xpub_hint().into());
    }

    /// Write every global from the VM state (route, can-go-back, lock, toast,
    /// home — and activity, but only while its screen is shown: formatting
    /// every visible row on an unrelated navigation would stall large
    /// histories).
    fn sync_all(&mut self) {
        let cur = self.router.current();
        if cur != self.synced_route {
            let left = std::mem::replace(&mut self.synced_route, cur);
            self.wipe_left_route_secrets(left, cur);
            // P6-AS9b: the create form off the screen waits for nothing.
            if left == Screen::AssetCreate {
                self.asset_create_off_screen();
            }
            // P6-V31: each visit to Settings → Network re-reads the pin
            // file, with the confirm step closed.
            if cur == Screen::SettingsNetwork {
                self.cert_pins.cancel();
                self.cert_pins.refresh();
            }
        }
        // P6-X132: the lock screen closes an open row menu — while the wallet
        // is locked, no item can run. Written on every sync (idempotent; the
        // overlay shows only while its txid is non-empty).
        if matches!(cur, Screen::Lock | Screen::LockReset) && self.row_menu.txid.is_some() {
            self.close_row_menu();
        }
        self.write_row_menu();
        if cur == Screen::AssetCreate {
            // P6-AS9b: Review follows a send that is still out.
            self.sync_asset_create();
        }
        self.app.global::<RouterGlobal>().set_route(cur as i32);
        // P6-BADGE-2-F1 (BADGE-2-R F1): the status legend is an overlay ON the
        // Activity screen, and every screen stays alive (app.slint shows and
        // hides them), so its open flag would outlive the visit. Off the
        // Activity route it is closed, whatever took the user away (a rail
        // pick, the narrow-window menu, the auto-lock push): each visit
        // starts with the legend hidden. A read, and a write only when open.
        if cur != Screen::Activity && self.app.global::<ActivityGlobal>().get_legend_open() {
            self.app.global::<ActivityGlobal>().set_legend_open(false);
        }
        self.app
            .global::<RouterGlobal>()
            .set_can_go_back(self.router.can_go_back());
        // P6-UI2a: the task screens' Back control (KitPageHeader) mirrors the
        // same state onto the Nav global — the header shows Back while there
        // is a back step.
        self.app
            .global::<NavGlobal>()
            .set_can_go_back(self.router.can_go_back());
        // P6-V10: the top strip's lock icon follows the VM's lock state.
        self.app
            .global::<TopStripGlobal>()
            .set_wallet_locked(!self.lock.is_unlocked());
        // P6-V46: the export card's button follows the lock state too.
        self.sync_export();
        // P6-V41b (finding 069 item 1): a Send form left stale while no Send
        // route was shown is pushed in the pass that shows it.
        if self.send_dirty && Self::send_route(cur) {
            self.sync_send_form();
        }
        // The rail's lit row needs no mirror here: app.slint binds
        // NavRail.selected-route to Router.route (nav-rail.slint).
        //
        // Fable 022 item 4: a section writes its global only when its
        // source changed since the last pass (its dirty flag — a user
        // action dirties ALL sections, a result path marks only what it
        // touched) or the section's screen is current (a screen entry
        // re-reads its global — the pre-flag behaviour for the screen the
        // user is on). Security and About sync directly from their own
        // callbacks and pump arms, never through here.
        //
        // P6-V41b (finding 069 item 1): the wallet screens (Home, Activity,
        // TxDetail, Futures, Settings, Receive, AddressBook, Assets) write
        // ONLY while shown — each global is read by its own screen alone, so
        // a hidden one keeps its dirty flag and is written by the pass that
        // enters it (this pass also writes the route, so the screen never
        // shows a stale frame). Lock, toast and the onboarding sections keep
        // the dirty-or-shown rule: their wipes must land while hidden.
        if self.sections.lock.dirty || cur == Screen::Lock {
            self.sections.lock.dirty = false;
            self.sections.lock.writes += 1;
            let g = self.app.global::<LockGlobal>();
            g.set_error(crate::i18n::tr_dyn(&self.lock.error()).into());
            g.set_unlock_in_flight(self.lock.unlock_in_flight());
            // P6-V19a: the code box, its line, the notice and the wait.
            g.set_code_shown(self.lock.code_shown());
            g.set_code_error(crate::i18n::tr_dyn(&self.lock.code_error()).into());
            g.set_notice(self.lock_notice_text());
            g.set_notice_good(self.lock.notice().is_empty() && self.second_factor.lock_line_good());
            g.set_wait_secs(i32::try_from(self.lock.wait_secs()).unwrap_or(i32::MAX));
        }
        // Onboarding create (P5-A2-1): step + line state. The name /
        // password / confirm fields are the USER's input — the VM never
        // writes them back here (it would stomp a half-typed value); they
        // clear only through explicit paths (the create result, leave).
        if self.sections.onboarding_create.dirty || cur == Screen::OnboardingCreate {
            self.sections.onboarding_create.dirty = false;
            self.sections.onboarding_create.writes += 1;
            let o = self.app.global::<OnboardingGlobal>();
            let oc = &mut self.onboarding_create;
            o.set_step(oc.step().discriminant());
            o.set_step_subtitle(oc.step_subtitle().as_ref().into());
            o.set_checks(oc.checklist().to_ui());
            o.set_name_error(crate::i18n::tr_dyn(oc.name_error()).into());
            o.set_password_error(crate::i18n::tr_dyn(oc.password_error()).into());
            o.set_confirm_error(oc.confirm_error().into());
            o.set_error(oc.error().into());
            o.set_create_in_flight(oc.create_in_flight());
            // P5-FX-014 (Fable 014): the words model rebuilds ONLY when the
            // seeds changed (the dirty flag) — `sync_all` runs on every pump
            // with a result, every Escape and most callbacks, so each pass used
            // to leave another 12–24 freed, un-wiped copies on the heap.
            // Built straight from the zeroized storage, with no intermediate
            // `Vec<String>`.
            if oc.refresh_words_model() {
                let words: Vec<SharedString> = oc
                    .words_ref()
                    .iter()
                    .map(|w| SharedString::from(w.as_str()))
                    .collect();
                o.set_words(slint::ModelRc::from(words.as_slice()));
            }
            let v = oc.verify_labels();
            o.set_verify_labels(slint::ModelRc::from([
                SharedString::from(v[0].as_str()),
                SharedString::from(v[1].as_str()),
                SharedString::from(v[2].as_str()),
            ]));
            o.set_wrong_slot(oc.wrong_slot().map_or(-1, |s| s as i32));
            o.set_words_show_left(oc.words_show_left());
            o.set_leave_ask(oc.leave_ask());
            o.set_created(oc.created());
        }
        // Onboarding restore (P5-A2-2): step + line state. As with create,
        // the name / password / confirm / words / passphrase fields are the
        // USER's input — never written back here (stomping a half-typed
        // value); they clear only through explicit paths (submit, the
        // restore result).
        if self.sections.onboarding_restore.dirty || cur == Screen::OnboardingRestore {
            self.sync_onboarding_restore();
        }
        // Onboarding import (P5-A2-3): step + row state. Like restore, the
        // name / password / confirm / source fields are user input — never
        // written back (they would stomp typed values); the pump clears
        // them on a successful outcome instead.
        if self.sections.onboarding_import.dirty || cur == Screen::OnboardingImport {
            self.sync_onboarding_import();
        }
        // Onboarding services (P5-A2-3): load state + toggle rows.
        if self.sections.onboarding_services.dirty || cur == Screen::OnboardingServices {
            self.sections.onboarding_services.dirty = false;
            self.sections.onboarding_services.writes += 1;
            let o = self.app.global::<OnboardingServicesGlobal>();
            let os = &self.onboarding_services;
            o.set_load_state(os.load_state().discriminant());
            o.set_fiat_price(os.fiat_price());
            o.set_update_check(os.update_check());
            o.set_ipfs_sel(os.ipfs_sel().discriminant());
            o.set_ipfs_on(os.ipfs_sel() != onboarding_services::IpfsSel::Off);
            o.set_error(os.error().into());
            o.set_save_in_flight(os.save_in_flight());
            o.set_saved(os.saved());
            // P5-FX-021: the import's restore warnings (the import VM holds
            // them until the next submit) — one line each on the services
            // screen.
            o.set_import_warnings(slint::ModelRc::from(
                self.onboarding_import
                    .warnings()
                    .iter()
                    .map(|w| SharedString::from(crate::vm::messages::import_note(w).as_ref()))
                    .collect::<Vec<_>>()
                    .as_slice(),
            ));
            o.set_has_import_warnings(!self.onboarding_import.warnings().is_empty());
            o.set_import_of_core_file(
                self.onboarding_import
                    .warnings()
                    .iter()
                    .any(|w| w == WALLET_DAT_ONE_WALLET_WARNING),
            );
        }
        if self.sections.toast.dirty {
            self.sections.toast.dirty = false;
            self.sections.toast.writes += 1;
            self.sync_toast();
        }
        if cur == Screen::Home {
            self.sections.home.dirty = false;
            self.sections.home.writes += 1;
            self.write_home();
        }
        if cur == Screen::Activity {
            self.sections.activity.dirty = false;
            self.sections.activity.writes += 1;
            self.sync_activity();
        }
        if cur == Screen::TxDetail {
            self.sections.tx_detail.dirty = false;
            self.sections.tx_detail.writes += 1;
            self.sync_tx_detail();
        }
        if cur == Screen::Futures {
            self.sections.futures.dirty = false;
            self.sections.futures.writes += 1;
            self.sync_futures();
        }
        if cur == Screen::Settings || cur == Screen::SettingsNetwork {
            self.sections.settings.dirty = false;
            self.sections.settings.writes += 1;
            if cur == Screen::Settings {
                self.sync_settings();
            }
            if cur == Screen::SettingsNetwork {
                self.sync_network();
            }
        }
        if cur == Screen::Receive {
            self.sections.receive.dirty = false;
            self.sections.receive.writes += 1;
            self.sync_receive();
        }
        if cur == Screen::AddressBook {
            self.sections.address_book.dirty = false;
            self.sections.address_book.writes += 1;
            self.sync_address_book();
        }
        if cur == Screen::Assets || cur == Screen::AssetDetail {
            self.sections.assets.dirty = false;
            self.sections.assets.writes += 1;
            if cur == Screen::Assets {
                self.sync_assets();
            }
            if cur == Screen::AssetDetail {
                self.sync_asset_detail();
            }
        }
    }

    /// Assets refreshes asked for this run (P6-FSHOTS-F1a): screen entries
    /// plus wallet flushes while an Assets screen is shown — a test hook.
    #[must_use]
    pub fn assets_refreshes(&self) -> u64 {
        self.assets_refreshes
    }

    /// How many times `send_sheet_cancelled` ran this run (P6-V10) — a test
    /// hook: the top strip's Home on a review sheet cancels the draft once.
    #[must_use]
    pub fn sheet_cancel_count(&self) -> u64 {
        self.sheet_cancels
    }

    /// How many `Core::lock` requests went out this run, from the idle timer
    /// and the strip's lock button alike (P6-V10) — a test hook.
    #[must_use]
    pub fn core_lock_requests(&self) -> u64 {
        self.core_lock_requests
    }

    /// How many times the `Home` global was written this run (P6-V41b,
    /// finding 069 item 1) — a test hook: flushes while another screen is
    /// shown write none; entering Home writes it once.
    #[must_use]
    pub fn home_syncs(&self) -> u64 {
        self.home_syncs
    }

    /// How many Send form syncs the AppVm ran this run (P6-V41b) — a test
    /// hook: balance flushes and prices while no Send route is shown push
    /// nothing; showing the form pushes the latest state once.
    #[must_use]
    pub fn send_syncs(&self) -> u64 {
        self.send_syncs
    }

    /// How many times the restore screen's month list was built this run
    /// (P6-V41b, finding 069 item 7) — a test hook: once per month, not
    /// once per `sync_all` pass.
    #[must_use]
    pub fn restore_months_builds(&self) -> u32 {
        self.restore_months_builds
    }

    /// How many `Core::settings` loads the services and Settings autoloads
    /// issued this run (P6-V41b, finding 069 item 2) — a test hook: a load
    /// that keeps failing backs off in pump passes instead of going out on
    /// every tick.
    #[must_use]
    pub fn settings_loads(&self) -> u64 {
        self.settings_loads
    }

    /// Snapshot of the per-section global-write counters (see
    /// [`SectionWrites`]) — a test hook for the dirty-flag tests.
    #[must_use]
    pub fn section_writes(&self) -> SectionWrites {
        let s = &self.sections;
        SectionWrites {
            lock: s.lock.writes,
            onboarding_create: s.onboarding_create.writes,
            onboarding_restore: s.onboarding_restore.writes,
            onboarding_import: s.onboarding_import.writes,
            onboarding_services: s.onboarding_services.writes,
            home: s.home.writes,
            toast: s.toast.writes,
            activity: s.activity.writes,
            tx_detail: s.tx_detail.writes,
            futures: s.futures.writes,
            settings: s.settings.writes,
            receive: s.receive.writes,
            address_book: s.address_book.writes,
            assets: s.assets.writes,
        }
    }

    /// Write the `AssetDetail` global from the assets VM (P5-A4-1/P5-A4-1b):
    /// the selected asset's detail plus the send form's state (only while
    /// its screen is shown).
    fn sync_asset_detail(&mut self) {
        // P6-AS10: Mint waits for a synced wallet, by the rule Core's mint
        // asks at the draft and again at the confirm: the live sync at the
        // tip, nothing left unscanned, and the scan settled. Read here, so
        // the page never shows an older answer than the rest of its state.
        let synced = self.mint_synced();
        self.assets.set_synced(synced);
        assets::sync_detail_to_global(&self.app, &mut self.assets);
    }

    /// The wallet is synced as a mint needs it (P6-AS10). P6-AS9b: a scan
    /// with no state yet is not a settled one, as Core reads it.
    fn mint_synced(&self) -> bool {
        let steady = self.home.sync().is_some_and(|s| {
            s.phase == rl_core::api::SyncPhase::SteadyState && s.uncovered_below.is_none()
        });
        let scan = match self.scan_state_seam {
            Some(seam) => seam,
            None => rl_core::spv::spv_scan_state(),
        };
        steady && scan == Some(rl_core::spv::ScanState::Settled)
    }

    /// P6-X153: while the wallet's first scan runs, Core refuses every send
    /// and asset create (`CoreError::FirstScanPending`): Next, Review and the
    /// asset page's Send are greyed and say why, and Activity says that its
    /// list is not whole yet. Read on the 200 ms tick, from the flag Core's
    /// own refusal reads; the screens are written when it changes.
    fn sync_first_scan(&mut self) {
        let on = self
            .first_scan_seam
            .unwrap_or_else(rl_core::spv::spv_first_scan_pending);
        if on == self.first_scan {
            return;
        }
        self.first_scan = on;
        self.assets.set_first_scan(on);
        self.asset_create.set_first_scan(on);
        // P6-X158: the scan ended after Activity held rows back: on that
        // screen, its first page is asked at once (elsewhere, on entry).
        if self.activity.set_first_scan(on) && self.route() == Screen::Activity {
            for ctx in self.activity.first_page_plan() {
                self.issue_history(ctx, None);
            }
        }
        // P6-X159 (the owner, 12-01): Home's Send is greyed while the first
        // scan runs and says why on hover (Core's own sentence, already in
        // all 25 languages — messages).
        self.app
            .global::<HomeGlobal>()
            .set_send_off_reason(messages::while_first_scan(on, messages::FIRST_SCAN_PENDING));
        if let Some(send_vm) = &self.send_vm {
            send_vm
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_first_scan(on);
        }
        self.sync_send_form();
        self.sections.activity.dirty = true;
        match self.route() {
            Screen::Activity => self.sync_activity(),
            Screen::AssetCreate => self.sync_asset_create(),
            Screen::AssetDetail => self.sync_asset_detail(),
            _ => {}
        }
    }

    /// Tests and shots without a node: whether the first scan runs, instead
    /// of the process-wide answer (read on the next tick).
    pub fn set_first_scan_seam(&mut self, on: Option<bool>) {
        self.first_scan_seam = on;
    }

    /// Tests and shots without a node: the scan state Mint reads instead of
    /// the process-wide one.
    pub fn set_scan_state_seam(&mut self, state: Option<rl_core::spv::ScanState>) {
        self.scan_state_seam = Some(state);
    }

    /// Bring the `Home` global up to date with the home VM (P5-B1-1): the
    /// balances card, the fiat line, the sync pill and the recent-activity
    /// model. P6-V41b (finding 069 item 1): written only while Home is
    /// shown; otherwise the section is marked and the `sync_all` pass that
    /// enters Home writes it.
    fn sync_home(&mut self) {
        if self.router.current() == Screen::Home {
            self.write_home();
        } else {
            self.sections.home.dirty = true;
        }
    }

    /// Write the `Home` global now (counted for the P6-V41b test hook).
    fn write_home(&mut self) {
        self.home_syncs += 1;
        // P6-X69c: X69's settled-state slot is the ONLY source of Home's
        // "not final yet" note (design §3.3) — poll it in; the slot is
        // sticky (`None` before any scan phase ran in this process), so
        // the VM keeps a test-seam value the app never overrides.
        self.home.set_scan_state(rl_core::spv::spv_scan_state());
        home::sync_to_global(&self.app, &self.home, home::unix_now());
        // P6-X159: a wallet that opens mid-scan shows the grey Send at once —
        // every Home sync re-derives the reason from the flag `sync_first_scan`
        // reads (otherwise a fresh window's "" would win until the next tick).
        self.app
            .global::<HomeGlobal>()
            .set_send_off_reason(messages::while_first_scan(
                self.first_scan,
                messages::FIRST_SCAN_PENDING,
            ));
    }

    /// The routes that show the Send form's state (the form and its review
    /// sheets) — P6-V41b.
    const fn send_route(s: Screen) -> bool {
        matches!(
            s,
            Screen::Send | Screen::SendReview | Screen::SendReviewFuture
        )
    }

    /// Push the send VM to the `SendForm` global (P6-V41b, finding 069 item
    /// 1): only while a Send route is shown; otherwise the form is marked
    /// stale and `sync_all` pushes it in the pass that shows a Send route.
    fn sync_send_form(&mut self) {
        let Some(send_vm) = self.send_vm.clone() else {
            return;
        };
        if !Self::send_route(self.router.current()) {
            self.send_dirty = true;
            return;
        }
        self.send_dirty = false;
        self.send_syncs += 1;
        let mut g = send_vm.lock().unwrap_or_else(|p| p.into_inner());
        send::sync(&self.app, &mut g);
    }

    /// Write the `Activity` global from the activity VM (P5-B1-2): the rows
    /// model, the filter/search mirrors, the load-more guard and the legend
    /// (PLAN §7.1).
    fn sync_activity(&mut self) {
        let now = home::unix_now();
        activity::sync_to_global(&self.app, &self.activity, now);
    }

    /// Write the `TxDetail` global from the tx detail VM (P5-B1-3): the badge
    /// and the "n of 6" line, the amount/time, the fee lines, the label, the
    /// input/output models and the explorer link.
    fn sync_tx_detail(&self) {
        tx_detail::sync_to_global(&self.app, &self.tx_detail);
    }

    /// Write the toast global: the message, and the dwell (sticky = never).
    fn sync_toast(&self) {
        match self.toasts.current() {
            Some(t) => {
                self.app
                    .set_toast_ticks(if t.sticky { i32::MAX } else { TOAST_TICKS });
                self.app.invoke_toast_show(t.message.as_str().into());
            }
            None => {
                self.app.invoke_toast_hide();
            }
        }
    }
}

/// Non-sticky toast dwell: 20 ticks × `Theme.m-normal` (200 ms) = 4 s
/// (decision 2). The `toast-ticks` property in ui/app.slint mirrors this.
const TOAST_TICKS: i32 = 20;

/// The toast queue's waiting-line cap (P5-FX-007, Fable 007): beyond this
/// many queued toasts, the oldest drops.
const TOAST_QUEUE_CAP: usize = 5;

/// Hook the app's globals to the VM (main and the UI tests share this).
///
/// The closures capture only the shared VM — never the window — so the
/// callback table does not pin the app (cookbook pattern 3/4 wiring).
pub fn wire(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    // P6-V26: the Tools screen and Send's "Open Input Consolidation".
    tools::wire_tools(app, vm);
    second_factor::wire_second_factor(app, vm);
    backup::wire_backup(app, vm);
    export::wire_export(app, vm);
    collateral::wire_collateral(app, vm);
    // P6-AS9a: the create-asset form's callbacks (the screen is wired once,
    // like the rest of the globals — its visibility is route-driven).
    asset_create::wire_asset_create(app, vm);
    let v = vm.clone();
    app.global::<RouterGlobal>().on_escape(move || {
        with_vm(&v, |vm| vm.escape());
    });
    // P6-UI2a: the task screens' Back control (KitPageHeader) fires Nav.back.
    // It routes through the SAME handler as the window Escape key above —
    // one path, not a copy — so whatever Escape does (dismiss a toast, cancel
    // the send sheet, pop the stack) Back does too, and can never leave a
    // screen Escape could not leave.
    let v = vm.clone();
    app.global::<NavGlobal>().on_back(move || {
        with_vm(&v, |vm| vm.escape());
    });
    // P6-V10 (findings 016 / 011): the top strip's Home and lock buttons.
    let v = vm.clone();
    app.global::<TopStripGlobal>().on_home_pressed(move || {
        with_vm(&v, |vm| vm.home_pressed());
    });
    let v = vm.clone();
    app.global::<TopStripGlobal>().on_lock_pressed(move || {
        with_vm(&v, |vm| vm.lock_pressed());
    });
    // P6-V19b: the lock tooltip shows / hides (not activity).
    let v = vm.clone();
    app.global::<TopStripGlobal>()
        .on_lock_tooltip_changed(move |showing| {
            with_vm(&v, |vm| vm.lock_tooltip_changed(showing));
        });
    let v = vm.clone();
    app.global::<Toasts>().on_dismissed(move || {
        with_vm(&v, |vm| vm.on_toast_dismissed());
    });
    let v = vm.clone();
    app.global::<LockGlobal>().on_unlock_requested(move || {
        with_vm(&v, |vm| vm.request_unlock());
    });
    let v = vm.clone();
    app.global::<LockGlobal>().on_lost_authenticator(move || {
        with_vm(&v, |vm| vm.lost_authenticator());
    });
    let v = vm.clone();
    app.global::<LockGlobal>().on_forgot_password(move || {
        with_vm(&v, |vm| vm.forgot_password());
    });
    let v = vm.clone();
    app.global::<AutoLock>().on_tick(move || {
        with_vm(&v, |vm| vm.on_auto_lock_tick());
    });
    // Real user input (window-level key/pointer hooks + Send-form mirrors,
    // P5-FX-007) resets the idle clock. Toasts and pump results never call
    // this — they arrive without any input.
    // P6-V34b: kit fields, kit switches and scroll areas raise this from
    // inside Slint callbacks, so it can arrive while the same (UI) thread
    // already holds the VM: a caller filling a field through its
    // accessible value, or VM code that fires a callback synchronously.
    // The Mutex is not re-entrant, so blocking here would hang the UI
    // thread for good (the asset_live harness hung exactly so). When the
    // VM is held, that input is already inside a VM call: skip the note.
    let v = vm.clone();
    app.global::<AutoLock>()
        .on_activity(move || match v.try_lock() {
            Ok(mut guard) => guard.note_activity(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().note_activity(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        });
    // P6-X132: the row menu (one global, every row screen). The three
    // callbacks carry the UI's intent to the VM; the item states come back
    // through `write_row_menu` (called from sync_all and the open/detail
    // paths). Each syncs after the VM mutates so the globals follow in the
    // same tick.
    let v = vm.clone();
    app.global::<RowMenu>()
        .on_opened(move |txid: SharedString, x: f32, y: f32, keyboard: bool| {
            with_vm(&v, |vm| {
                vm.row_menu_opened(txid.as_str(), x, y, keyboard);
            });
        });
    let v = vm.clone();
    app.global::<RowMenu>()
        .on_chosen(move |item: RowMenuItemId| {
            with_vm(&v, |vm| vm.row_menu_choose(item));
        });
    let v = vm.clone();
    app.global::<RowMenu>().on_closed(move || {
        with_vm(&v, |vm| vm.row_menu_closed());
    });
    let v = vm.clone();
    app.global::<RowMenu>().on_moved(move |delta: i32| {
        with_vm(&v, |vm| vm.row_menu_moved(delta));
    });
    // Onboarding create (P5-A2-1): every action callback syncs after the VM
    // mutates, so the globals follow in the same tick.
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_create_requested(move || {
            with_vm(&v, |vm| vm.request_create());
        });
    // P6-X136 item 2: the Cancel button beside Create abandons the wizard and
    // returns to Welcome (its only entry), clearing the typed identity.
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_cancel_requested(move || {
            with_vm(&v, |vm| vm.cancel_create());
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_password_edited(
        move |t: SharedString, name: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_create_mut()
                    .password_edited(t.as_str(), name.as_str());
                vm.sync_all();
            });
        },
    );
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_confirm_edited(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().confirm_edited();
            vm.sync_all();
        });
    });
    // P6-X121: the repeat field's blur.
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_confirm_blurred(move |p: SharedString, c: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_create_mut()
                    .confirm_blurred(p.as_str(), c.as_str());
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_wrote_down(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().i_wrote_them_down();
            vm.sync_all();
        });
    });
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_show_words_again(move || {
            with_vm(&v, |vm| {
                let _ = vm.onboarding_create_mut().show_words_again();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_verify_submitted(
        move |a0: SharedString, a1: SharedString, a2: SharedString| {
            with_vm(&v, |vm| {
                let done = vm.onboarding_create_mut().submit_verify(&[
                    a0.to_string(),
                    a1.to_string(),
                    a2.to_string(),
                ]);
                if done {
                    // Verify complete: Home, unlocked, secrets cleared
                    // (decision 1).
                    vm.finish_onboarding();
                }
                vm.sync_all();
            });
        },
    );

    // Onboarding restore (P5-A2-2): the form actions. Each callback syncs
    // after the VM mutates, so the globals follow in the same tick.
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_words_edited(move |t: SharedString| {
            with_vm(&v, |vm| vm.words_edited(t.as_str()));
        });
    // P6-V20: the password checklist (the password or the name changed).
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>().on_password_edited(
        move |t: SharedString, name: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_restore_mut()
                    .password_edited(t.as_str(), name.as_str());
                vm.sync_all();
            });
        },
    );
    // P6-X121: the repeat field's blur and edit.
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>().on_confirm_blurred(
        move |p: SharedString, c: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_restore_mut()
                    .confirm_blurred(p.as_str(), c.as_str());
                vm.sync_all();
            });
        },
    );
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_confirm_edited(move || {
            with_vm(&v, |vm| {
                vm.onboarding_restore_mut().confirm_edited();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_count_selected(move |n: i32| {
            with_vm(&v, |vm| vm.word_count_selected(n));
        });
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_birthday_selected(move |sel: i32| {
            with_vm(&v, |vm| vm.birthday_selected(sel));
        });
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_mode_selected(move |m: i32| {
            with_vm(&v, |vm| vm.mode_selected(m));
        });
    // P6-X63b: the import screen's Private / Fast cards (the same component).
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_mode_selected(move |m: i32| {
            with_vm(&v, |vm| vm.import_mode_selected(m));
        });
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_restore_requested(move || {
            with_vm(&v, |vm| vm.request_restore());
        });
    let v = vm.clone();
    app.global::<OnboardingRestoreGlobal>()
        .on_cancel_requested(move || {
            with_vm(&v, |vm| vm.cancel_restore());
        });

    // Onboarding import (P5-A2-3): the form actions.
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_source_selected(move |n: i32| {
            with_vm(&v, |vm| {
                let before = vm.onboarding_import.source_sel();
                vm.onboarding_import_mut().source_selected(n);
                // P7-W3: a source change wipes the wallet file's own
                // password (the field comes off with its row), masked
                // again.
                if vm.onboarding_import.source_sel() != before {
                    let g = vm.app.global::<OnboardingImportGlobal>();
                    g.set_dat_password(SharedString::new());
                }
                vm.sync_all();
            });
        });
    // P7-S3: the import form's month picker (the restore form's list).
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_birthday_selected(move |sel: i32| {
            with_vm(&v, |vm| vm.import_birthday_selected(sel));
        });
    // P6-V20: the password checklist (the password or the name changed).
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>().on_password_edited(
        move |t: SharedString, name: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut()
                    .password_edited(t.as_str(), name.as_str());
                vm.sync_all();
            });
        },
    );
    // P6-X148: the Core password was edited or left, and the switch below it.
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_dat_password_edited(move |t: SharedString, name: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut()
                    .dat_password_edited(t.as_str(), name.as_str());
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_dat_password_left(move |t: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut().dat_password_left(t.as_str());
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_dat_keep_changed(move |keep: bool| {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut().dat_keep_changed(keep);
                vm.sync_all();
            });
        });
    // P6-X121: the repeat field's blur and edit.
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>().on_confirm_blurred(
        move |p: SharedString, c: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut()
                    .confirm_blurred(p.as_str(), c.as_str());
                vm.sync_all();
            });
        },
    );
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_confirm_edited(move || {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut().confirm_edited();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_source_edited(move || {
            with_vm(&v, |vm| {
                vm.onboarding_import_mut().source_edited();
                vm.sync_all();
            });
        });
    // P6-X135: the key field blurred while not empty: judged like the
    // submit pre-check (the same sentence a failed import shows).
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>().on_source_blurred(
        move |kind: i32, text: SharedString| {
            let t = Zeroizing::new(text.to_string());
            with_vm(&v, |vm| {
                vm.onboarding_import_mut().source_blurred(kind, &t);
                vm.sync_all();
            });
        },
    );
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_import_requested(move || {
            with_vm(&v, |vm| vm.request_import());
        });
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_cancel_requested(move || {
            with_vm(&v, |vm| vm.cancel_import());
        });
    // P6-X145: "Choose dump file…" — the system's Open dialog (the VM locks
    // the button and the field until the answer lands).
    let v = vm.clone();
    app.global::<OnboardingImportGlobal>()
        .on_choose_requested(move || {
            with_vm(&v, |vm| vm.import_choose_requested());
        });

    // Onboarding services (P5-A2-3): the toggle actions (each one re-fires
    // a save when a wallet is loaded — see OnboardingServicesVm).
    let v = vm.clone();
    app.global::<OnboardingServicesGlobal>()
        .on_fiat_price_changed(move |checked: bool| {
            with_vm(&v, |vm| {
                vm.onboarding_services_mut().set_fiat_price(checked);
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingServicesGlobal>()
        .on_update_check_changed(move |checked: bool| {
            with_vm(&v, |vm| {
                vm.onboarding_services_mut().set_update_check(checked);
                vm.sync_all();
            });
        });
    // P6-X105: the name-check switch — the same door write as Settings >
    // Services (saved at once; "Done" does not save it again).
    let v = vm.clone();
    app.global::<OnboardingServicesGlobal>()
        .on_name_check_changed(move |checked: bool| {
            with_vm(&v, |vm| vm.set_name_check(checked));
        });
    let v = vm.clone();
    app.global::<OnboardingServicesGlobal>()
        .on_ipfs_selected(move |n: i32| {
            with_vm(&v, |vm| {
                vm.onboarding_services_mut().set_ipfs(n);
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingServicesGlobal>()
        .on_done_requested(move || {
            with_vm(&v, |vm| vm.request_services_done());
        });

    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_dismiss_leave_ask(move || {
            with_vm(&v, |vm| {
                vm.onboarding_create_mut().dismiss_leave_ask();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_confirm_leave(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().confirm_leave();
            // Leaving confirmed: pop the screen when the router can (the
            // startup root has nothing to pop to — the VM reset alone).
            if vm.router.can_go_back() {
                let _ = vm.router.go_back();
            }
            vm.sync_all();
        });
    });
    // P6-X118: the scan notice's OK and Escape.
    let v = vm.clone();
    app.global::<HomeGlobal>().on_scan_notice_closed(move || {
        with_vm(&v, AppVm::close_scan_notice);
    });
    // Home Send / Receive (P5-B1-1 decision 5): forward navigation — the
    // screen's own action pushes the route (Escape pops back to Home).
    let v = vm.clone();
    app.global::<HomeGlobal>().on_send_requested(move || {
        with_vm(&v, |vm| vm.navigate(Screen::Send));
    });
    let v = vm.clone();
    app.global::<HomeGlobal>().on_receive_requested(move || {
        with_vm(&v, |vm| vm.navigate(Screen::Receive));
    });
    // Home "See all" (P5-FX-002a item 3): the link beside "Recent activity"
    // is forward navigation to the full Activity screen (Escape pops back).
    let v = vm.clone();
    app.global::<HomeGlobal>().on_see_all_requested(move || {
        with_vm(&v, |vm| vm.navigate(Screen::Activity));
    });
    // P6-V28 (finding 031): a recent-activity row opens the transaction, as an
    // Activity row does.
    let v = vm.clone();
    app.global::<HomeGlobal>().on_row_clicked(move |txid| {
        with_vm(&v, |vm| vm.open_tx_detail(txid.to_string()));
    });
    // Home "Scan paused — Resume" banner (P5-FX-004b, the owner D5): the
    // button resumes the paused scan — queued on the command thread like
    // cancel (never takes the slot locks `restart` holds).
    let v = vm.clone();
    app.global::<HomeGlobal>()
        .on_resume_scan_requested(move || {
            with_vm(&v, |vm| vm.resume_scan());
        });
    // P6-X80: the old-backup question's answers ("Send again" = true).
    let v = vm.clone();
    app.global::<HomeGlobal>()
        .on_held_sends_answered(move |send_again| {
            with_vm(&v, |vm| vm.answer_held_sends(send_again));
        });
    // Welcome screen (P5-FX-002a item 1): the three choices are forward
    // navigation into the onboarding flows (a wallet-less start routes
    // here; Escape pops back to the welcome screen).
    let v = vm.clone();
    app.global::<OnboardingWelcomeGlobal>()
        .on_create_selected(move || {
            with_vm(&v, |vm| vm.navigate(Screen::OnboardingCreate));
        });
    let v = vm.clone();
    app.global::<OnboardingWelcomeGlobal>()
        .on_restore_selected(move || {
            with_vm(&v, |vm| vm.navigate(Screen::OnboardingRestore));
        });
    // P6-X165: the third welcome button — "Import a Key or Wallet" — opens
    // the chooser page; each of its rows then takes `import_selected` (or
    // the backup file's screen), and its Back / Escape come back here.
    let v = vm.clone();
    app.global::<OnboardingWelcomeGlobal>()
        .on_import_choose_selected(move || {
            with_vm(&v, |vm| vm.navigate(Screen::OnboardingImportChoose));
        });
    // P6-X165: the import chooser's rows. A type's row opens the import
    // form on that source (the existing `import_selected` — the chooser is
    // the form's only entrance now); the Raptor Lite backup file's row
    // opens the backup-restore screen (wired in backup.rs); Back returns
    // to Welcome (Escape pops the same way, through the root's handler).
    let v = vm.clone();
    app.global::<OnboardingImportChooseGlobal>()
        .on_source_selected(move |source: i32| {
            with_vm(&v, |vm| vm.import_selected(source));
        });
    let v = vm.clone();
    app.global::<OnboardingImportChooseGlobal>()
        .on_cancel_requested(move || with_vm(&v, AppVm::cancel_import_choose));
    // Nav rail / menu panel (P5-FX-002a items 2–3): a pick resets the stack
    // to [Home] or [Home, X] (vm.nav_to — never a push, so a pick never
    // lands deeper than one step from Home). The callback carries the
    // `Screen` discriminant; an unknown one (a stale panel) is dropped.
    let v = vm.clone();
    app.global::<NavGlobal>().on_item_selected(move |d| {
        if let Some(s) = Screen::from_discriminant(d) {
            with_vm(&v, |vm| vm.nav_to(s));
        }
    });
    // Settings root pages (P5-FX-002a item 4): Network / Security / About
    // are forward navigation (the VM pushes the route).
    let v = vm.clone();
    app.global::<SettingsGlobal>().on_page_selected(move |n| {
        let s = match n {
            0 => Screen::SettingsNetwork,
            1 => Screen::SettingsSecurity,
            2 => Screen::About,
            _ => return, // unknown index: nothing to navigate to
        };
        with_vm(&v, |vm| vm.navigate(s));
    });
    // Activity (P5-B1-2): the chips, the label search and the scroll-to-end
    // load-more all land here — every one re-plans paging in the VM.
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_filter_selected(move |d| {
        with_vm(&v, |vm| vm.on_activity_filter(d));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>()
        .on_kind_toggled(move |i, on| {
            with_vm(&v, |vm| vm.on_activity_kind(i, on));
        });
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_label_changed(move |q| {
        with_vm(&v, |vm| vm.on_activity_label(q.to_string()));
    });
    // P6-X143: the dates drop-down and the two custom day buttons / their
    // card.
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_dates_picked(move |i| {
        with_vm(&v, |vm| vm.on_activity_dates_picked(i));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>()
        .on_day_picked(move |side, keyboard| {
            with_vm(&v, |vm| vm.on_activity_day(side, keyboard));
        });
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_day_cleared(move |side| {
        with_vm(&v, |vm| vm.on_activity_day_cleared(side));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_day_done(move |side| {
        with_vm(&v, |vm| vm.on_activity_day_done(side));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_day_cancelled(move || {
        with_vm(&v, |vm| vm.on_activity_day_cancelled());
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>()
        .on_load_more_requested(move || {
            with_vm(&v, |vm| vm.on_activity_load_more());
        });
    // Tx detail (P5-B1-3): an activity row tap opens the tx (the VM issues
    // the `Core::tx_detail` fetch and pushes the route), and the screen's
    // explorer links (P6-V13: the txid, each address, the one-time notice)
    // reach the system browser through the VM.
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_row_clicked(move |txid| {
        with_vm(&v, |vm| vm.open_tx_detail(txid.to_string()));
    });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_open_tx_in_explorer(move || {
            with_vm(&v, |vm| vm.on_explorer_link(None));
        });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_open_address_in_explorer(move |a| {
            with_vm(&v, |vm| vm.on_explorer_link(Some(a.to_string())));
        });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_explorer_notice_confirmed(move || {
            with_vm(&v, |vm| vm.on_explorer_notice(true));
        });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_explorer_notice_cancelled(move || {
            with_vm(&v, |vm| vm.on_explorer_notice(false));
        });
    let v = vm.clone();
    app.global::<FuturesGlobal>().on_ticked(move || {
        with_vm(&v, |vm| vm.on_futures_tick());
    });
    // P6-X76a: the page's one "Send a future" opens Send as a future send.
    let v = vm.clone();
    app.global::<FuturesGlobal>()
        .on_send_future_pressed(move || {
            with_vm(&v, |vm| vm.send_future());
        });
    // P6-X130: a history row (click, or Return/Space with the row focused)
    // opens the transaction — the same page Home's and Activity's rows open;
    // Back returns to Futures (the router's back step).
    let v = vm.clone();
    app.global::<FuturesGlobal>()
        .on_history_row_clicked(move |txid| {
            with_vm(&v, |vm| vm.open_tx_detail(txid.to_string()));
        });
    let v = vm.clone();
    app.global::<FuturesGlobal>().on_see_all_requested(move || {
        with_vm(&v, |vm| vm.show_activity_of(TxKind::Future));
    });
    // Settings (P5-B3-1): the currency chips (persist through
    // `Core::set_settings`), the explorer-links toggle and the theme rows
    // (both persist to gui.toml at once).
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_currency_selected(move || {
            with_vm(&v, |vm| vm.on_currency_selected());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_explorer_links_changed(move || {
            with_vm(&v, |vm| vm.on_explorer_links());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>().on_theme_selected(move || {
        with_vm(&v, |vm| vm.on_theme_selected());
    });
    let v = vm.clone();
    app.global::<SettingsGlobal>().on_scheme_selected(move || {
        with_vm(&v, |vm| vm.on_scheme_selected());
    });
    // Settings > Language (P6-L0: the Welcome screen fires the same callbacks).
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_language_picked(move |index: i32| {
            with_vm(&v, |vm| vm.on_language_picked(index));
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_language_search_edited(move || {
            with_vm(&v, |vm| vm.on_language_search_edited());
        });
    // Settings > Time (P6-V44).
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_time_format_selected(move || {
            with_vm(&v, |vm| vm.on_time_format_selected());
        });
    // Settings > Decimal places (P6-X37).
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_rtm_decimals_selected(move || {
            with_vm(&v, |vm| vm.on_rtm_decimals_selected());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_time_zone_manual_changed(move || {
            with_vm(&v, |vm| vm.on_time_zone_manual_changed());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_time_zone_picked(move |index: i32| {
            with_vm(&v, |vm| vm.on_time_zone_picked(index));
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_time_zone_search_edited(move || {
            with_vm(&v, |vm| vm.on_time_zone_search_edited());
        });
    // Services section (P5-B3-1b: the shared onboarding VM): the toggles
    // and IPFS rows delegate to the settings VM (the global's in-out
    // binding already moved the new value) and save at once.
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_services_fiat_changed(move |checked: bool| {
            with_vm(&v, |vm| {
                vm.settings.set_services_fiat_price(checked);
                vm.request_services_save();
            });
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_services_update_changed(move |checked: bool| {
            with_vm(&v, |vm| {
                vm.settings.set_services_update_check(checked);
                vm.request_services_save();
            });
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_services_name_check_changed(move |checked: bool| {
            with_vm(&v, |vm| vm.set_name_check(checked));
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_services_ipfs_selected(move |n: i32| {
            with_vm(&v, |vm| {
                vm.settings.set_services_ipfs(n);
                vm.request_services_save();
            });
        });
    // Network & peers (P5-B3-1): the live field edits, the Electrum toggle
    // and save (validate → gui.toml → `CoreHandle::restart`).
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_socks5_edited(move || {
            with_vm(&v, |vm| vm.on_socks5_edited());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_electrum_edited(move || {
            with_vm(&v, |vm| vm.on_electrum_edited());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_electrum_changed(move || {
            with_vm(&v, |vm| vm.on_electrum_changed());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_socks5_toggled(move || {
            with_vm(&v, |vm| vm.on_socks5_toggled());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_show_peers_changed(move || {
            with_vm(&v, |vm| vm.on_show_peers_changed());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_save_network(move || {
            with_vm(&v, |vm| vm.on_save_network());
        });
    // P6-V31: "Trust the new certificate" and its confirm step.
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_trust_cert_clicked(move || {
            with_vm(&v, |vm| vm.on_trust_cert_clicked());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_trust_cert_cancelled(move || {
            with_vm(&v, |vm| vm.on_trust_cert_cancelled());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_trust_cert_confirmed(move || {
            with_vm(&v, |vm| vm.on_trust_cert_confirmed());
        });

    // Security screen (P5-B3-2): the two closed-lane password actions, the
    // live auto-lock edit and the field edits (each syncs after the VM
    // mutates, so the globals follow in the same tick).
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_words_password_edited(move |_t: SharedString| {
            with_vm(&v, |vm| {
                vm.security_mut().words_password_edited();
                vm.sync_security();
            });
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_old_password_edited(move || {
            with_vm(&v, |vm| {
                vm.security_mut().old_password_edited();
                vm.sync_security();
            });
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_new_password_edited(move |t: SharedString| {
            with_vm(&v, |vm| {
                vm.security_mut().new_password_edited(t.as_str());
                vm.sync_security();
            });
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_confirm_password_edited(move || {
            with_vm(&v, |vm| {
                vm.security_mut().confirm_password_edited();
                vm.sync_security();
            });
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_show_words_requested(move || {
            with_vm(&v, |vm| vm.request_export_words());
        });
    // P6-V14 (finding 020): "Hide words".
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_hide_words_requested(move || {
            with_vm(&v, |vm| vm.hide_words());
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>().on_change_requested(move || {
        with_vm(&v, |vm| vm.request_change_password());
    });
    // P6-V19c: the "Ask again before sending" switch, its prompt, and
    // "Lock now".
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_ask_again_changed(move || {
            with_vm(&v, |vm| vm.on_ask_again_changed());
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_ask_confirm_requested(move || {
            with_vm(&v, |vm| vm.request_set_ask_again());
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_ask_cancel_requested(move || {
            with_vm(&v, |vm| vm.cancel_ask_prompt());
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_lock_now_requested(move || {
            with_vm(&v, |vm| vm.security_lock_now());
        });
    let v = vm.clone();
    app.global::<SecurityGlobal>()
        .on_auto_lock_edited(move |t: SharedString| {
            with_vm(&v, |vm| vm.on_auto_lock_edited(t.as_str()));
        });

    // About screen (P5-B3-2): the update check (metadata only — decision 4).
    let v = vm.clone();
    app.global::<AboutGlobal>()
        .on_check_updates_requested(move || {
            with_vm(&v, |vm| vm.request_update_check());
        });
    // P6-X89: the maker links (the logo and the `6uplabs.com` line) and the
    // credits' source line open their constant URLs through the About
    // opener seam (the explorer links' launcher).
    let v = vm.clone();
    app.global::<AboutGlobal>().on_open_maker_site(move || {
        with_vm(&v, |vm| vm.about_open_maker_site());
    });
    let v = vm.clone();
    app.global::<AboutGlobal>().on_open_source_page(move || {
        with_vm(&v, |vm| vm.about_open_source_page());
    });
    let v = vm.clone();
    app.global::<AboutGlobal>().on_open_problems_page(move || {
        with_vm(&v, |vm| vm.about_open_problems_page());
    });

    // Receive (P5-B2-1): Copy writes the address through the Clipboard trait
    // (pattern 25, outcome → toast) and "New address" asks Core for the next
    // unused one. The amount / label fields (P5-B2-1b) report their text —
    // the VM builds the `raptoreum:` URI and re-encodes the QR.
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_copy_requested(move || {
        with_vm(&v, |vm| vm.copy_address());
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>()
        .on_new_address_requested(move || {
            with_vm(&v, |vm| vm.new_address());
        });
    // P6-X74: the "New address" panel's buttons.
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_panel_confirm(move || {
        with_vm(&v, AppVm::confirm_new_address_warning);
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_panel_close(move || {
        with_vm(&v, AppVm::close_new_address_panel);
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_panel_backup(move |words| {
        with_vm(&v, |vm| vm.open_new_address_backup(words));
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_amount_edited(move |t| {
        with_vm(&v, |vm| vm.on_receive_amount_edited(t.to_string()));
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_label_edited(move |t| {
        with_vm(&v, |vm| vm.on_receive_label_edited(t.to_string()));
    });
    // P6-V11 (Fable 015 / 062 item 9): the label save, the payment link,
    // the address list's row presses and "Show more".
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_label_commit(move || {
        with_vm(&v, AppVm::on_receive_label_commit);
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>()
        .on_link_copy_requested(move || {
            with_vm(&v, AppVm::copy_payment_link);
        });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_row_selected(move |i| {
        let i = usize::try_from(i).unwrap_or(usize::MAX);
        with_vm(&v, |vm| vm.on_receive_row_selected(i));
    });
    let v = vm.clone();
    app.global::<ReceiveGlobal>()
        .on_row_copy_requested(move |i| {
            let i = usize::try_from(i).unwrap_or(usize::MAX);
            with_vm(&v, |vm| vm.copy_receive_row(i));
        });
    let v = vm.clone();
    app.global::<ReceiveGlobal>().on_more_requested(move || {
        with_vm(&v, AppVm::on_receive_more);
    });
    // Address book (P5-B2-2): the Add button, the form fields (typed text
    // is mirrored into the VM — it never reaches Core until Save), Save /
    // Cancel and the per-row Edit / Delete / Send (pick-for-Send) all land
    // here; writes go through `Core::set_label` on the command thread.
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_add_requested(move || {
        with_vm(&v, |vm| vm.on_book_add());
    });
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_name_edited(move |t| {
        with_vm(&v, |vm| vm.on_book_name_edited(t.to_string()));
    });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_address_edited(move |t| {
            with_vm(&v, |vm| vm.on_book_address_edited(t.to_string()));
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_save_clicked(move || {
        with_vm(&v, |vm| vm.on_book_save());
    });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_cancel_clicked(move || {
            with_vm(&v, |vm| vm.on_book_cancel());
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_confirm_accepted(move || {
            with_vm(&v, |vm| vm.on_book_confirm_accept());
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_confirm_declined(move || {
            with_vm(&v, |vm| vm.on_book_confirm_decline());
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_edit_clicked(move |i| {
        with_vm(&v, |vm| vm.on_book_edit(i));
    });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_delete_clicked(move |i| {
            with_vm(&v, |vm| vm.on_book_delete(i));
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_use_clicked(move |i| {
        with_vm(&v, |vm| vm.use_book_contact(i));
    });
    // P6-X72: the contact copy, and "My addresses" (copy, label edit, Show
    // more).
    let v = vm.clone();
    app.global::<AddressBookGlobal>().on_copy_clicked(move |i| {
        with_vm(&v, |vm| vm.copy_book_contact(i));
    });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_own_copy_clicked(move |i| {
            with_vm(&v, |vm| vm.copy_book_own(i));
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_own_edit_clicked(move |i| {
            with_vm(&v, |vm| vm.on_book_own_edit(i));
        });
    let v = vm.clone();
    app.global::<AddressBookGlobal>()
        .on_own_more_requested(move || {
            with_vm(&v, AppVm::on_book_own_more);
        });
    // Tx detail label edit (P5-B2-2 decision 1): "Edit label" opens the
    // field (prefilled with the current label), the field mirrors its text
    // into the draft, Save issues `Core::set_label` for the tx's own
    // address ("" clears it) and Cancel closes without writing.
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_edit_label_requested(move || {
            with_vm(&v, |vm| vm.on_tx_label_edit_requested());
        });
    let v = vm.clone();
    app.global::<TxDetailGlobal>().on_set_label_text(move |t| {
        with_vm(&v, |vm| vm.on_tx_label_text(t.to_string()));
    });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_save_label_clicked(move || {
            with_vm(&v, |vm| vm.on_tx_label_save());
        });
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_cancel_label_clicked(move || {
            with_vm(&v, |vm| vm.on_tx_label_cancel());
        });
    // Tx detail txid row (P6-UI2b): the copy icon fires copy-txid-requested —
    // the FULL txid to the clipboard (pattern 25; AppVm::copy_txid runs the
    // write on the command thread and toasts the outcome).
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_copy_txid_requested(move || {
            with_vm(&v, |vm| vm.copy_txid());
        });
    // P6-M9: an input/output row's copy icon (its FULL address).
    let v = vm.clone();
    app.global::<TxDetailGlobal>()
        .on_copy_address_requested(move |a| {
            with_vm(&v, |vm| vm.copy_tx_address(a.to_string()));
        });
    // Assets (P5-A4-1): a row tap opens the asset detail (the data is
    // already in the VM — no fetch). The detail's send form + send-requested
    // flow is wired by `vm::assets::wire_asset_send` (P5-A4-1b), which main
    // calls beside `wire_send` with the shared review VM + door.
    let v = vm.clone();
    app.global::<AssetsGlobal>()
        .on_row_clicked(move |asset_id| {
            with_vm(&v, |vm| vm.open_asset_detail(asset_id.to_string()));
        });
    // P6-AS9a: the `Create asset` button opens the form (Back returns to
    // the list).
    let v = vm.clone();
    app.global::<AssetsGlobal>().on_create_requested(move || {
        with_vm(&v, |vm| vm.create_asset_requested());
    });
    // P6-X144: the page's "Recent activity" — a row click (and Return /
    // Space on the focused row) opens the transaction page; Back returns
    // to Assets (the screen's KeyBindings).
    let v = vm.clone();
    app.global::<AssetsGlobal>()
        .on_history_row_clicked(move |txid| {
            with_vm(&v, |vm| vm.open_tx_detail(txid.to_string()));
        });
    // P6-X144: the heading's "See all" opens the Activity screen with only
    // the Assets switch on (Escape pops back).
    let v = vm.clone();
    app.global::<AssetsGlobal>().on_see_all_requested(move || {
        with_vm(&v, |vm| vm.show_activity_of(TxKind::Asset));
    });
}

/// Bootstrap the send flow in the running app (P5-A3-F2 — P5-A3-R N1):
/// create the form and review view models on `chain`, wire the form's field
/// handlers ([`send::wire`]) and register the real Next/review handlers
/// (`send::wire_next_review` / `send::wire_review`) over `door`. Production
/// passes the process Core handle door (`send::CoreDoor`); the tests inject
/// a fake `send::ReviewDoor` (the live test drives the same calls with its
/// teed door). Returns the shared VMs (the app holds them for the run).
///
/// `app_vm` (P5-A4-1b, P5-FX-010): the app VM, when available — the sheet's
/// navigation and toasts ride the result channel (the door closures are
/// `Send`-constrained): the plain flow's Next posts `VmResult::SendSheetOpen`,
/// the close paths post `SendSheetClosed`, a sent confirm posts
/// `SendConfirmed` (stack reset to `[Home]` + the queued "Sent …" toast).
/// `None` (tests without an app VM) keeps the direct route/toast writes.
/// (P5-B2-F2: the form VM is also bound onto the app VM here — the enter
/// hook pre-fills it from a picked contact.)
pub fn wire_send(
    app: &Rc<App>,
    chain: Chain,
    door: Arc<dyn send::ReviewDoor>,
    app_vm: Option<&Rc<Mutex<AppVm>>>,
) -> (Arc<Mutex<send::SendVm>>, Arc<Mutex<send::ReviewVm>>) {
    let send_vm = Arc::new(Mutex::new(send::SendVm::new(chain)));
    // The sheet's base request is unknown until the first Next — the
    // pending review VM gets it from `start_review` (the form's
    // `build_request`) when the draft fires.
    let review = Arc::new(Mutex::new(send::ReviewVm::pending(chain)));
    // P5-B2-F2: the enter hook needs the form VM to pre-fill it from a
    // picked contact (the same bootstrap point that wires the sheet's
    // close paths through `app_vm`).
    if let Some(app_vm) = app_vm {
        let mut g = app_vm.lock().unwrap_or_else(|p| p.into_inner());
        g.set_send_vm(send_vm.clone());
        // P6-V19b: the sheet's lock-status reads go through its door.
        g.set_spend_door(door.clone(), review.clone());
    }
    send::wire(app, &send_vm);
    send::wire_next_review(app, &send_vm, &review, &door, app_vm);
    send::wire_review(app, &review, &send_vm, &door, app_vm);
    (send_vm, review)
}

/// The one toast an activity `Core` call failure shows (a history page or
/// the aux fetch): a fixed line, never the error's text.
fn activity_error_toast() -> Toast {
    Toast {
        kind: ToastKind::Error,
        message: crate::i18n::tr("Failed to load activity history").into_owned(),
        sticky: false,
    }
}

/// Take the VM (poison recovery: a panicked holder is replaced, the state
/// lives in plain data — no locks across it) and run `f`.
fn with_vm(vm: &Rc<Mutex<AppVm>>, f: impl FnOnce(&mut AppVm)) {
    let mut guard = vm.lock().unwrap_or_else(|p| p.into_inner());
    f(&mut guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_toast_maps_every_variant() {
        let t = warning_toast(&CoreWarning::LowPeers(2));
        assert_eq!(t.kind, ToastKind::Info);
        assert!(!t.sticky);
        assert_eq!(t.message, "Few peers connected (2)");

        let t = warning_toast(&CoreWarning::Rescan(
            "re-scanned blocks 100..110".to_owned(),
        ));
        assert_eq!(t.kind, ToastKind::Warning);
        assert!(!t.sticky);
        assert_eq!(t.message, "re-scanned blocks 100..110");

        let t = warning_toast(&CoreWarning::ElectrumDisagreement(
            "electrum vs p2p mismatch".to_owned(),
        ));
        assert_eq!(t.kind, ToastKind::Error);
        assert!(t.sticky, "ElectrumDisagreement is sticky until dismissed");

        // P6-X113: out of time is a plain warning that leaves on its own;
        // every other class keeps Core's own words, sticky.
        let t = warning_toast(&CoreWarning::ElectrumDisagreement(format!(
            "{}: electrum exchange deadline (60s and 20ms per proof reply) exceeded: a server was too slow or trickled",
            rl_core::spv::ELECTRUM_TOO_SLOW
        )));
        assert_eq!(t.kind, ToastKind::Warning);
        assert!(!t.sticky);
        assert_eq!(
            t.message,
            "The Electrum servers were too slow. Using the peer-to-peer network instead (slower, more private)."
        );
        // P6-X121: a history too long for a fast import is a plain warning
        // that leaves on its own; both forms carry the same plain words and
        // every other class keeps Core's own words, sticky.
        for text in [
            format!(
                "{}: over the 10000-entry cap (history burst: one address over the cap)",
                rl_core::spv::HISTORY_TOO_LARGE
            ),
            format!(
                "{}: history.burst: electrum rpc error (code -8): History too large",
                rl_core::spv::HISTORY_TOO_LARGE
            ),
        ] {
            let t = warning_toast(&CoreWarning::ElectrumDisagreement(text.to_owned()));
            assert_eq!(t.kind, ToastKind::Warning, "{text}");
            assert!(!t.sticky, "{text}");
            assert_eq!(t.message, HISTORY_TOO_LARGE_LINE, "{text}");
        }
        // P6-X121: a broken exchange is a plain passing warning too; the
        // cross-check's disagreement starts the same and stays (below).
        for text in [
            "electrum exchange failed: prove burst: electrum server closed the connection",
            "electrum exchange failed: electrum completeness cross-check failed: server closed",
        ] {
            let t = warning_toast(&CoreWarning::ElectrumDisagreement(text.to_owned()));
            assert_eq!(t.kind, ToastKind::Warning, "{text}");
            assert!(!t.sticky, "{text}");
            assert_eq!(
                t.message,
                "The Electrum servers couldn't finish the request. Using the peer-to-peer network instead (slower, more private)."
            );
        }
        for text in [
            "no reachable electrum server: a:1: refused",
            "electrum tip disagreement: the server's tip is another block",
            "electrum exchange failed: electrum completeness cross-check disagreed: status differs",
            "unproven electrum fact",
        ] {
            let t = warning_toast(&CoreWarning::ElectrumDisagreement(text.to_owned()));
            assert_eq!(t.kind, ToastKind::Error, "{text}");
            assert!(t.sticky, "{text}");
            assert_eq!(t.message, text);
        }

        let t = warning_toast(&CoreWarning::Message("note".to_owned()));
        assert_eq!(t.kind, ToastKind::Info);
        assert!(!t.sticky);
        assert_eq!(t.message, "note");

        // P6-X65: the attach failure is a warning, not a note — Core's
        // text as is, sent once per failing spell; it leaves on its own
        // like the other warnings (the attach may land a round later).
        let t = warning_toast(&CoreWarning::Message(
            rl_core::spv::ATTACH_FAILED_WARNING.to_owned(),
        ));
        assert_eq!(t.kind, ToastKind::Warning);
        assert!(!t.sticky);
        assert_eq!(t.message, rl_core::spv::ATTACH_FAILED_WARNING);

        // P6-X136: the "no watched addresses" notice is the CLI's; no toast.
        let of = |m: &str| CoreWarning::Message(m.to_owned());
        assert!(is_cli_only_notice(&of(
            rl_core::spv::NO_WATCHED_ADDRESSES_WARNING
        )));
        assert!(!is_cli_only_notice(&of(
            rl_core::spv::ATTACH_FAILED_WARNING
        )));

        // Fable 017 D2 (P5-FX-017b): the phase/error fields don't reach
        // the user — one plain toast regardless of which phase fell.
        let t = warning_toast(&CoreWarning::FinalityUnavailable {
            phase: "sml".to_owned(),
            error: "spv phase `sml` failed: scripted outage".to_owned(),
        });
        assert_eq!(t.kind, ToastKind::Warning);
        assert!(!t.sticky);
        assert_eq!(
            t.message,
            "Instant and ChainLock checks are unavailable for now; payments still arrive."
        );
    }

    /// P6-F006 item 5: the auto-lock decision from the two idle readings.
    /// A wall-clock jump (the machine suspended past the limit while the
    /// monotonic clock barely moved) must lock on the next tick; a normal
    /// idle run locks on the monotonic reading; neither reading alone locks
    /// before the limit; and a wall-clock rollback (NTP) falls back to the
    /// monotonic reading.
    #[test]
    fn auto_lock_due_from_the_clock_pair() {
        let limit = Duration::from_secs(300); // the 5-minute idle limit

        // Suspend case: monotonic barely advanced (1 s) but the wall clock
        // jumped a full day (86400 s) while the laptop was closed. The wall
        // reading alone trips the lock — this is the bug the fix addresses.
        assert!(AppVm::auto_lock_due(
            Duration::from_secs(1),
            Duration::from_secs(86_400),
            limit
        ));

        // Normal idle: the wall and monotonic clocks advance together; the
        // monotonic reading alone reaches the limit.
        assert!(AppVm::auto_lock_due(limit, limit, limit));

        // Not yet idle: both readings are under the limit — no lock.
        assert!(!AppVm::auto_lock_due(
            Duration::from_secs(120),
            Duration::from_secs(120),
            limit
        ));

        // Exactly the limit: a wallet idle for exactly `limit` locks.
        assert!(AppVm::auto_lock_due(Duration::from_secs(0), limit, limit));

        // Wall-clock rollback (NTP set the clock back): the wall reading is
        // ZERO (duration_since None → ZERO) but the monotonic elapsed still
        // reached the limit, so the lock still fires.
        assert!(AppVm::auto_lock_due(limit, Duration::ZERO, limit));
    }

    #[test]
    fn toast_queue_one_visible_at_a_time() {
        let mut q = ToastQueue::new();
        assert!(q.is_empty());

        q.push(Toast {
            kind: ToastKind::Info,
            message: "a".into(),
            sticky: false,
        });
        q.push(Toast {
            kind: ToastKind::Error,
            message: "b".into(),
            sticky: true,
        });
        assert_eq!(q.len(), 2);
        assert!(q.current().is_none(), "nothing shows until promoted");

        assert_eq!(q.promote().map(|t| t.message.clone()), Some("a".to_owned()));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("a"));
        assert_eq!(q.len(), 2);

        assert_eq!(q.dismiss().map(|t| t.message.clone()), Some("a".to_owned()));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("b"));
        assert!(!q.is_empty());

        assert_eq!(q.dismiss().map(|t| t.message.clone()), Some("b".to_owned()));
        assert!(q.is_empty());
        assert_eq!(q.promote(), None);
    }

    #[test]
    fn sticky_toast_does_not_auto_promote_over_manual_dismissal_order() {
        // Sticky vs non-sticky ordering is pure queue discipline here: the
        // KIND decides dwell (the VM sets the ticks), the QUEUE decides order.
        let mut q = ToastQueue::new();
        q.push(Toast {
            kind: ToastKind::Error,
            message: "sticky".into(),
            sticky: true,
        });
        q.push(Toast {
            kind: ToastKind::Info,
            message: "plain".into(),
            sticky: false,
        });
        let _ = q.promote();
        // The sticky one is on screen; dismissing it manually promotes the next.
        assert_eq!(q.dismiss().map(|t| t.sticky), Some(true));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("plain"));
    }

    fn plain(message: &str) -> Toast {
        Toast {
            kind: ToastKind::Info,
            message: message.to_owned(),
            sticky: false,
        }
    }

    /// P6-X24 (delta a5F7): a sticky toast on screen stays until it is
    /// dismissed; a newer toast of any kind, sticky or not, waits behind it.
    /// A sticky toast raised again (each Receive call re-raises the
    /// wallet-file-changed one) collapses wherever the first copy is. Red
    /// before: the newer toast replaced and dropped the sticky one
    /// (P5-FX-007).
    #[test]
    fn a_sticky_toast_stays_until_dismissed_and_newer_ones_wait() {
        let mut q = ToastQueue::new();
        let changed = wallet_file_changed_toast();
        q.push(changed.clone());
        let _ = q.promote();
        q.push(plain("Few peers connected (1)"));
        assert_eq!(
            q.current(),
            Some(&changed),
            "the sticky toast stays on screen"
        );
        q.push(changed.clone());
        assert_eq!(q.len(), 2, "raised again: no second copy");

        let disagreed = Toast {
            kind: ToastKind::Error,
            message: "Electrum and P2P disagreed".to_owned(),
            sticky: true,
        };
        q.push(disagreed.clone());
        q.push(plain("Copied"));
        q.push(disagreed.clone());
        q.push(changed.clone());
        assert_eq!(q.len(), 4, "a waiting sticky toast collapses too");
        assert_eq!(q.current(), Some(&changed));

        assert_eq!(q.dismiss(), Some(changed));
        assert_eq!(q.current(), Some(&plain("Few peers connected (1)")));
        assert_eq!(
            q.dismiss().map(|t| t.message),
            Some("Few peers connected (1)".to_owned())
        );
        assert_eq!(
            q.current(),
            Some(&disagreed),
            "the second sticky toast's turn"
        );
        q.push(plain("Copied")); // equal to the last waiting one
        assert_eq!(q.len(), 2);
        assert_eq!(q.dismiss(), Some(disagreed));
        assert_eq!(q.current(), Some(&plain("Copied")));
    }

    /// P6-X24: the waiting line's cap drops the oldest ordinary toast, so a
    /// sticky toast waiting behind the one on screen survives a burst.
    #[test]
    fn the_queue_cap_keeps_a_waiting_sticky_toast() {
        let mut q = ToastQueue::new();
        q.push(plain("on screen"));
        let _ = q.promote();
        q.push(wallet_file_changed_toast());
        for i in 0..2 * TOAST_QUEUE_CAP {
            q.push(plain(&format!("burst {i}")));
        }
        assert_eq!(q.len(), 1 + TOAST_QUEUE_CAP, "the cap holds");
        let _ = q.dismiss();
        assert_eq!(q.current(), Some(&wallet_file_changed_toast()));
        let _ = q.dismiss();
        let last = 2 * TOAST_QUEUE_CAP - 1;
        let first_kept = last + 2 - TOAST_QUEUE_CAP;
        assert_eq!(
            q.current().map(|t| t.message.clone()),
            Some(format!("burst {first_kept}")),
            "the newest ordinary toasts are kept"
        );
    }

    fn sticky(message: &str) -> Toast {
        Toast {
            kind: ToastKind::Warning,
            message: message.to_owned(),
            sticky: true,
        }
    }

    /// P6-X54 (a5 GPT part 1 F6): at the cap, with only sticky toasts
    /// waiting, a routine toast is the one dropped; it never evicts a
    /// sticky one. An incoming sticky toast still drops the oldest. Red
    /// before: "Copied" evicted S1 and was queued last.
    #[test]
    fn a_routine_toast_never_evicts_a_waiting_sticky_one() {
        let mut q = ToastQueue::new();
        q.push(sticky("A"));
        let _ = q.promote();
        for i in 1..=TOAST_QUEUE_CAP {
            q.push(sticky(&format!("S{i}")));
        }
        q.push(plain("Copied"));
        assert_eq!(q.len(), 1 + TOAST_QUEUE_CAP, "the cap holds");
        let mut seen = Vec::new();
        while let Some(t) = q.dismiss() {
            seen.push(t.message);
        }
        let want: Vec<String> = std::iter::once("A".to_owned())
            .chain((1..=TOAST_QUEUE_CAP).map(|i| format!("S{i}")))
            .collect();
        assert_eq!(seen, want, "every sticky toast shows; 'Copied' never");

        // A sticky newcomer at the same cap drops the oldest sticky one.
        q.push(sticky("A"));
        let _ = q.promote();
        for i in 1..=TOAST_QUEUE_CAP {
            q.push(sticky(&format!("S{i}")));
        }
        q.push(sticky("late"));
        let _ = q.dismiss();
        assert_eq!(q.current(), Some(&sticky("S2")), "S1, the oldest, went");
    }

    /// P6-X24 (the owner, 11-25, Q1 = A; delta a5NW Q1): the lone-peer caveats
    /// after a send ("may still go through", "sent to one peer only") stay
    /// until dismissed, like the wallet-file-changed toast, so a queued
    /// warning can no longer replace them after 4 s. The texts are Core's,
    /// unchanged (P6-X28 owns the wording). The plain Unconfirmed line and
    /// other messages stay 4 s toasts. Red before: every `Message` was a
    /// 4 s toast.
    #[test]
    fn the_lone_peer_caveats_after_a_send_are_sticky() {
        use rl_core::broadcast::{SendNotes, send_warnings};
        let caveats = send_warnings(&SendNotes {
            unconfirmed: true,
            one_peer: true,
            reject_reason: Some("tx: bad-txns".into()),
        });
        assert_eq!(caveats.len(), 2);
        for w in &caveats {
            let t = warning_toast(w);
            assert!(t.sticky, "{t:?}");
            assert_eq!(t.kind, ToastKind::Info);
            let CoreWarning::Message(m) = w else {
                panic!("a message: {w:?}");
            };
            assert_eq!(&t.message, m, "Core's text, unchanged");
        }
        let plain_unconfirmed = send_warnings(&SendNotes {
            unconfirmed: true,
            one_peer: false,
            reject_reason: None,
        });
        assert_eq!(plain_unconfirmed.len(), 1);
        assert!(!warning_toast(&plain_unconfirmed[0]).sticky);
    }

    /// P6-X61 (X53-d1 N2): a message is a send caveat only when it ENDS
    /// with the caution sentence, in Core's two forms (the refusal that
    /// kept its record, the Unconfirmed warning), or is the one-peer line;
    /// a text that only quotes the sentence is not. Red with `contains`:
    /// the quoting texts were sticky caveats.
    #[test]
    fn a_send_caveat_ends_with_the_caution() {
        use rl_core::broadcast::{
            COINS_RESERVED, MAY_STILL_GO_THROUGH, ONE_PEER_WARNING, REFUSED_BY_TWO_PEERS,
        };
        let kept = format!("{REFUSED_BY_TWO_PEERS} (tx: bad-txns). {MAY_STILL_GO_THROUGH}.");
        let unconfirmed =
            format!("Sent. A peer rejected it (x). {MAY_STILL_GO_THROUGH}. {COINS_RESERVED}");
        for caveat in [kept.as_str(), unconfirmed.as_str(), ONE_PEER_WARNING] {
            assert!(is_send_caveat(caveat), "{caveat:?}");
        }
        for other in [
            format!("A peer said ({MAY_STILL_GO_THROUGH}.) and more"),
            format!("{MAY_STILL_GO_THROUGH}. Something else."),
            format!("{MAY_STILL_GO_THROUGH} (quoted)"),
            format!("{MAY_STILL_GO_THROUGH}. {COINS_RESERVED} later"),
        ] {
            assert!(!is_send_caveat(&other), "{other:?}");
        }
    }

    /// P6-X79 item 2: a peer's double-spend report after a send ("Another
    /// transaction is spending the same coins …") stays until dismissed,
    /// like the other send caveats, in Core's words. Red before: it was a
    /// 4 s toast (it names neither caveat text `is_send_caveat` knew).
    #[test]
    fn the_double_spend_report_after_a_send_is_sticky() {
        use rl_core::broadcast::{SendNotes, send_warnings};
        let w = send_warnings(&SendNotes {
            unconfirmed: true,
            one_peer: false,
            reject_reason: Some("tx: txn-mempool-conflict".into()),
        });
        let [w @ CoreWarning::Message(m)] = w.as_slice() else {
            panic!("one message: {w:?}");
        };
        assert_eq!(m, rl_core::broadcast::CONFLICT_WARNING);
        let t = warning_toast(w);
        assert!(t.sticky, "{t:?}");
        assert_eq!(t.kind, ToastKind::Info);
        assert_eq!(&t.message, m, "Core's text, unchanged");
    }

    // ── P6-X76b review r1: the badge-read throttle and the flip ────────────

    // The testing backend is PER-THREAD (i-slint's `GLOBAL_CONTEXT` is a
    // thread-local), so init exactly once per test thread — a later test on
    // a fresh thread still gets its own backend, and a second VM within
    // this test does not re-init (which would panic `AlreadySet`).
    std::thread_local! {
        static SLINT_TEST_BACKEND_INITED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn ensure_slint_test_backend() {
        SLINT_TEST_BACKEND_INITED.with(|inited| {
            if !inited.get() {
                i_slint_backend_testing::init_no_event_loop();
                inited.set(true);
            }
        });
    }

    /// A node-less app VM on `route` (no `Core` handle): the badge read
    /// issues nothing, so the tests drive the throttle decision directly
    /// and land results through the same channel the command thread uses
    /// (`VmResult::FutureBadges`).
    fn badge_test_vm(route: Screen) -> AppVm {
        ensure_slint_test_backend();
        let app = Rc::new(crate::App::new().expect("app builds"));
        app.show().expect("app shows");
        let mut vm = AppVm::new(app, None, Duration::ZERO, route);
        vm.start();
        vm
    }

    /// Review P6-X76b r1 (the missing flip test, decision half): a new tip
    /// makes the throttle issue ONE badge read — and nothing again within
    /// 10 s (a second wallet move is kept; the tick serves the kept ask
    /// once the gap has passed). Red before: the logic was inline in the
    /// two callers and untested (every "flip" test set `spendable` by hand).
    #[test]
    fn a_new_tip_issues_one_badge_read_and_throttles_the_rest() {
        let mut vm = badge_test_vm(Screen::Home);
        // A new tip while Home shows: the first read goes out at once.
        assert_eq!(
            vm.badge_read(true),
            BadgeRead::Issue,
            "the first tip issues"
        );
        // Mirror what issue_future_badges sets once a read is sent (node-
        // less: no handle to send it through).
        vm.badges_in_flight = true;
        vm.badges_last = Some(Instant::now());
        // A second tip 3 s later: inside the gap — the ask is KEPT, not
        // issued.
        vm.badges_last = Some(Instant::now() - Duration::from_secs(3));
        assert_eq!(vm.badge_read(true), BadgeRead::Defer, "within the gap");
        vm.badges_due = true; // what wallet_moved_for_badges records
        // The tick within the gap: still nothing.
        assert_eq!(
            vm.badge_read(false),
            BadgeRead::No,
            "the tick waits out the gap"
        );
        // At 9 s: the kept ask is kept (the gap has not passed).
        vm.badges_last = Some(Instant::now() - Duration::from_secs(9));
        assert_eq!(vm.badge_read(false), BadgeRead::No, "9 s is inside the gap");
        // The read lands (the command thread): in flight clears.
        vm.badges_in_flight = false;
        // At 11 s: the kept ask goes out — one read, none again within 10 s.
        vm.badges_last = Some(Instant::now() - Duration::from_secs(11));
        assert_eq!(
            vm.badge_read(false),
            BadgeRead::Issue,
            "the kept ask at 11 s"
        );
        // A fresh tip 2 s after that read: throttled again (the gap
        // restarted at the read).
        vm.badges_last = Some(Instant::now() - Duration::from_secs(2));
        assert_eq!(vm.badge_read(true), BadgeRead::Defer, "the gap restarted");
        // A screen without badges never issues or keeps an ask.
        let other = badge_test_vm(Screen::Futures);
        assert_eq!(other.badge_read(true), BadgeRead::No, "no badge screen");
    }

    /// Review P6-X76b r1 (flip half): a new tip flushes the wallet (the
    /// throttled read goes out); until the RESULT lands the row stays
    /// locked (incoming badges read Core's `spendable` flag — never
    /// recomputed here); the result flips the row to unlocked through the
    /// same channel the command thread delivers it on.
    #[test]
    fn the_badge_read_result_flips_a_locked_row_to_unlocked() {
        let now = 1_700_000_000;
        let mut vm = badge_test_vm(Screen::Home);
        // The wallet: one send mined at 100 under tip 101 — a future with a
        // 2-block maturity confirmed at 100 (one block from maturity).
        vm.home_mut().set_tip(101);
        vm.home_mut().apply_tx(&rl_core::api::TxSummary {
            txid: Txid::of(&[7]),
            height: Some(100),
            timestamp: now,
            status: rl_core::api::TxStatus::Confirmed,
            net_sats: -2_000_000_000,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        });
        let lock = FutureLock {
            txid: Txid::of(&[7]),
            amount_sats: 2_000_000_000,
            maturity: Some(2),
            lock_time: None,
            confirmed_height: Some(100),
            confirmed_time: None,
            spendable: false,
            direction: rl_core::api::FutureDirection::Incoming,
            recipient: None,
        };
        vm.apply_future_badges(vec![lock.clone()]);
        let r = vm.home().rows(now).into_iter().next().expect("the row");
        // P6-X111: the future's lock is the row's one badge.
        assert_eq!(r.badge_kind, "future");
        assert!(!r.badge_unlocked);
        assert_eq!(r.badge_word, "Locked: 1 block");

        // A new tip arrives (the flush's moved-wallet path — it asks for the
        // read, which issues nothing node-less). Mirror its flight state:
        // within the gap nothing more is issued, by the move or the tick.
        vm.handle_flush(&UiFlush {
            tip: Some(crate::events::TipInfo {
                height: 102,
                hash: rl_core::BlockHash::of(&[9]),
                chainlocked: true,
            }),
            ..Default::default()
        });
        assert_eq!(vm.badge_read(true), BadgeRead::Issue, "the read is issued");
        vm.badges_in_flight = true;
        vm.badges_last = Some(Instant::now());
        assert_eq!(
            vm.badge_read(true),
            BadgeRead::Defer,
            "nothing again within 10 s"
        );
        assert_eq!(
            vm.badge_read(false),
            BadgeRead::No,
            "the tick waits out the gap"
        );

        // The read lands: at the new tip the ledger matured the coin — Core's
        // flag flips, delivered through the command thread's channel.
        let mut matured = lock;
        matured.spendable = true;
        vm.results_tx
            .send(VmResult::FutureBadges {
                locks: Some(vec![matured]),
            })
            .expect("result channel");
        assert!(vm.pump_results(), "the result is dispatched");

        let r = vm.home().rows(now).into_iter().next().expect("the row");
        // P6-X111: the padlock opens — the same badge, unlocked state.
        assert_eq!(r.badge_kind, "future");
        assert!(r.badge_unlocked, "the padlock opens");
        assert_eq!(r.badge_word, "Unlocked");
    }
}
