//! The create-asset form (P6-AS9a, P6-AS9b; ASSET-CREATE-SPEC §4 and §3.2,
//! card A9): the fields with their live 1.4 checks, the live maximum-supply
//! line (Q1), the name check (A11 + A9), the owner picker (`Your first
//! address` first, `New address` for a wallet that holds an HD receive
//! address — Q5) and the Mint-to picker (`Same as owner` default, wallet
//! addresses, the outside-address row with its confirm popup — Q3). Review
//! asks about the name once, builds the [`AssetCreateRequest`] and calls
//! `Core::draft_asset_create` through the door; the draft opens the shared
//! review sheet ([`create_sheet`], the mint's path), a refusal shows inline
//! and the form stays.
//!
//! The reserved names and the root pattern live in Core's `assets.cpp
//! IsAssetNameValid` — mirrored here as a display-side check because rl-gui
//! depends on rl-core only (PLAN §4.3); the draft still gets Core's own
//! refusal for anything missed.

use std::collections::HashSet;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, CoreError, OwnerChoice, TargetChoice,
};
use rl_core::asset_names::NameStatus;
use rl_core::broadcast::MAY_STILL_GO_THROUGH;
use rl_core::{Address, Chain};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::asset_mint::{
    IssueKind, IssueSheet, NOT_SYNCED, TAKEN_ON_NETWORK, is_core_sentence, is_sentence_around,
    outside_text,
};
use super::format::{self, group_digits};
use super::messages as m;
use super::router::Screen;
use super::tools::short_address;
use super::tx_detail::params_for;
use super::{AppVm, Toast, ToastKind, VmResult, flatten_result, is_send_caveat, send, with_vm};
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

/// Core's root-name rule (spec 1.4): 3 to 128 bytes, every byte in
/// `[A-Z0-9._]`. Mirrored locally for the live field check (see the module
/// doc for why).
fn is_valid_root_name(name: &str) -> bool {
    if !(NAME_MIN_LEN..=NAME_MAX_LEN).contains(&name.len()) {
        return false;
    }
    name.bytes()
        .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_'))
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

/// The amount per mint, when the field holds one.
fn amount_value(text: &str) -> Option<u64> {
    parse_u64(text).filter(|v| (1..=MAX_AMOUNT_PER_MINT).contains(v))
}

/// The number of mints, when the field holds one.
fn mints_value(text: &str) -> Option<u32> {
    let v = u32::try_from(parse_u64(text)?).ok()?;
    (1..=MAX_MINTS).contains(&v).then_some(v)
}

/// The decimals, when the field holds them.
fn decimals_value(text: &str) -> Option<u8> {
    let v = u8::try_from(parse_u64(text)?).ok()?;
    (v <= 8).then_some(v)
}

/// The amount-per-mint field (spec 4): a whole number, 1 to 21,000,000,000.
#[must_use]
pub fn amount_error(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return None;
    }
    match amount_value(text) {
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
    match mints_value(text) {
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
    match decimals_value(text) {
        Some(_) => None,
        None => Some(m::ASSET_DECIMALS_ERROR),
    }
}

/// The IPFS-hash field (spec 4): at most 128 bytes, as Core counts them;
/// empty is fine.
#[must_use]
pub fn ref_hash_error(text: &str) -> Option<&'static str> {
    if text.len() > MAX_REF_HASH_LEN {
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
    let (Some(amount), Some(mints)) = (amount_value(amount), mints_value(mints)) else {
        return String::new();
    };
    let Some(total) = amount.checked_mul(u64::from(mints)) else {
        return String::new();
    };
    if name.is_empty() {
        crate::i18n::tr_args(
            "Maximum supply: {} × {} mints = {}",
            &[
                amount.to_string().as_str(),
                mints.to_string().as_str(),
                total.to_string().as_str(),
            ],
        )
    } else {
        crate::i18n::tr_args(
            "Maximum supply: {} × {} mints = {} {}",
            &[
                amount.to_string().as_str(),
                mints.to_string().as_str(),
                total.to_string().as_str(),
                name,
            ],
        )
    }
}

/// A picker row, Consolidate's shape (tools.rs `row_text`):
/// "label · REJf93…3anB3e", or the short address alone.
fn choice_row(c: &AssetOwnerChoice, params: &rl_core::Params) -> String {
    labelled(c.label.as_deref(), &c.address.display(params))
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
    /// `Core::asset_name_check_enabled`: the Settings > Services switch.
    fn name_check_enabled(&self, done: Box<dyn FnOnce(bool) + Send + 'static>);
    /// `Core::asset_names_refresh` in the background (asked only with the
    /// check on); `done` once it ended, however it ended.
    fn names_refresh(&self, done: Box<dyn FnOnce() + Send + 'static>);
    /// `Core::asset_name_status`: the local list, and the explorer with
    /// `ask_explorer` (asked only with the check on).
    fn name_status(
        &self,
        name: String,
        ask_explorer: bool,
        done: Box<dyn FnOnce(NameStatus) + Send + 'static>,
    );
    /// `Core::set_asset_name_check`: the Settings > Services switch moved.
    fn set_name_check(
        &self,
        on: bool,
        done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>,
    );
    /// The form no longer waits for the explorer (it was left, the press
    /// ended, the wallet locked): a refresh or a question still out ends now.
    fn stop_explorer(&self);
}

/// The longest one explorer call of the form (the name-list refresh, or the
/// one question at Review) may take: "slow" is the Unknown state. It also
/// bounds how long such a call can keep one of the Core handle's lanes.
/// P6-X101 (P6-AS9b-R F4): 3 s — the button stays greyed without a word
/// saying why, and the spec asks one question at Review.
const EXPLORER_MAX: Duration = Duration::from_secs(3);

/// `work` until it is done, `stop` fires (its sender is gone), or
/// [`EXPLORER_MAX`] passed (`None` for the last two).
async fn until_stopped<T>(
    work: impl Future<Output = T>,
    stop: tokio::sync::oneshot::Receiver<()>,
) -> Option<T> {
    let mut work = pin!(work);
    let mut stop = pin!(stop);
    let race = poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    });
    tokio::time::timeout(EXPLORER_MAX, race)
        .await
        .ok()
        .flatten()
}

/// The form's stop pair (P6-X101, P6-AS9b-R Q5, extracted for the unit
/// test): one sender per explorer call still out. `stoppable()` gives a
/// call its stop receiver; `stop_all()` drops every sender still held —
/// ending every refresh or question out, the same way
/// `AssetCreateDoor::stop_explorer` does.
#[derive(Default)]
struct ExplorerStops {
    senders: Mutex<Vec<tokio::sync::oneshot::Sender<()>>>,
}

impl ExplorerStops {
    /// The stop side of a new explorer call.
    fn stoppable(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut senders = self.senders.lock().unwrap_or_else(|p| p.into_inner());
        senders.retain(|s| !s.is_closed());
        senders.push(tx);
        rx
    }

    /// End every call still out.
    fn stop_all(&self) {
        self.senders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

/// The production door: every call runs on the Core command thread.
pub struct CoreAssetCreateDoor {
    handle: CoreHandle,
    /// One sender per explorer call still out (dropping it ends the call).
    stops: ExplorerStops,
}

impl CoreAssetCreateDoor {
    /// A door over the app's Core handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self {
            handle,
            stops: ExplorerStops::default(),
        }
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

    fn name_check_enabled(&self, done: Box<dyn FnOnce(bool) + Send + 'static>) {
        self.handle.call(
            move |core, rt| rt.block_on(core.asset_name_check_enabled()),
            move |res| done(res.unwrap_or(false)),
        );
    }

    fn names_refresh(&self, done: Box<dyn FnOnce() + Send + 'static>) {
        let stop = self.stops.stoppable();
        self.handle.call(
            move |core, rt| {
                // A refresh that is stopped or too slow keeps the pages it
                // stored (Core resumes there); a failure is a hint less.
                let _ = rt.block_on(until_stopped(core.asset_names_refresh(), stop));
            },
            move |_| done(),
        );
    }

    fn name_status(
        &self,
        name: String,
        ask_explorer: bool,
        done: Box<dyn FnOnce(NameStatus) + Send + 'static>,
    ) {
        let stop = ask_explorer.then(|| self.stops.stoppable());
        self.handle.call(
            move |core, rt| match stop {
                None => rt.block_on(core.asset_name_status(&name, false)),
                Some(stop) => rt
                    .block_on(until_stopped(core.asset_name_status(&name, true), stop))
                    .unwrap_or(NameStatus::Unknown),
            },
            move |res| done(res.unwrap_or(NameStatus::Unknown)),
        );
    }

    fn set_name_check(
        &self,
        on: bool,
        done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>,
    ) {
        self.handle.call(
            move |core, rt| rt.block_on(core.set_asset_name_check(on)),
            move |res| done(flatten_result(res)),
        );
    }

    fn stop_explorer(&self) {
        self.stops.stop_all();
    }
}

/// How a create's Confirm ended, for the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    /// Broadcast: the form empties and the list shows the asset.
    Sent,
    /// The network has another asset of this name (S-E1): nothing spent, the
    /// fields stay, the name shows as taken.
    Taken,
    /// It may still go through: the form empties, so the same create is not
    /// one press away again.
    Unknown,
    /// Not sent: the fields stay.
    NotSent,
}

impl CreateOutcome {
    /// The outcome of a Confirm's result.
    #[must_use]
    pub fn of<T>(res: &Result<T, CoreError>) -> Self {
        match res {
            Ok(_) => Self::Sent,
            Err(CoreError::BroadcastRejected { reason, .. })
                if is_sentence_around(reason, TAKEN_ON_NETWORK) =>
            {
                Self::Taken
            }
            Err(CoreError::Other(m)) if may_have_gone_out(m) => Self::Unknown,
            Err(_) => Self::NotSent,
        }
    }
}

/// Core's refusals with no type of their own say "nothing was sent" (or are
/// one of its whole sentences) when that is so; a refusal BEFORE signing —
/// a stale draft, no broadcaster wired (P6-X101, P6-AS9b-R F1) — is not
/// sent too; any other text is an answer the wallet does not know (a call
/// that died half-way), so the create may be out.
fn may_have_gone_out(m: &str) -> bool {
    m.contains(MAY_STILL_GO_THROUGH)
        || !(is_core_sentence(m)
            || m.to_ascii_lowercase().contains("nothing was sent")
            // Core's pre-signing refusals, exactly as send.rs words them.
            || m.starts_with("draft is stale")
            || m.starts_with("no broadcaster wired"))
}

/// The words for a create the wallet or the network refused at Confirm:
/// Core's own sentence when it has one (S-R1..7, S-E1..6, alone: the send's
/// "Two network peers refused" and its Priority offer are not for a create),
/// else the send's message. A result the wallet does not know says that the
/// create may still go through, never that it failed.
#[must_use]
pub fn create_error_message(e: &CoreError) -> String {
    match e {
        CoreError::BroadcastRejected { reason, .. } if is_core_sentence(reason) => {
            crate::i18n::tr_dyn(reason)
        }
        CoreError::BroadcastRejected { reason, .. } => crate::i18n::tr_args(
            "The network did not accept this. Nothing was spent. ({})",
            &[reason.as_str()],
        ),
        CoreError::Other(m) if is_core_sentence(m) || m.contains(MAY_STILL_GO_THROUGH) => {
            crate::i18n::tr_dyn(m)
        }
        // P6-X101 (P6-AS9b-R F1): the stale draft is Core's pre-signing
        // refusal — nothing was sent, so the form reads it as such (its own
        // words, not the network's). A missing broadcaster keeps the send's
        // line (the `other` arm below).
        CoreError::Other(m) if m.starts_with("draft is stale") => {
            crate::i18n::tr(m::ASSET_CREATE_STALE).into_owned()
        }
        CoreError::Other(m) if may_have_gone_out(m) => crate::i18n::tr(
            "This payment may still go through; check Activity before sending again.",
        )
        .into_owned(),
        CoreError::StillSyncing => crate::i18n::tr(NOT_SYNCED).into_owned(),
        other => send::confirm_error_message(other),
    }
}

/// What ties a review sheet (and its late draft) to the Review press that
/// asked for it; never an asset id (those are hex).
#[must_use]
pub fn press_context(press: u64) -> String {
    format!("create {press}")
}

/// `{label} · {short address}`, or the short address alone.
fn labelled(label: Option<&str>, address: &str) -> String {
    let short = short_address(address);
    match label {
        Some(l) if !l.is_empty() => crate::i18n::tr_args("{} · {}", &[l, short.as_str()]),
        _ => short,
    }
}

/// The create review sheet (spec 4): exactly what Core drafted, with
/// `choices` only for the labels of the wallet's own addresses.
#[must_use]
pub fn create_sheet(
    context: &str,
    d: &AssetCreateDraft,
    choices: &[AssetOwnerChoice],
    params: &rl_core::Params,
) -> IssueSheet {
    let label_of = |a: &Address| {
        choices
            .iter()
            .find(|c| c.address == *a)
            .and_then(|c| c.label.as_deref())
    };
    let owner = labelled(
        d.owner_label.as_deref().or_else(|| label_of(&d.owner)),
        &d.owner.display(params),
    );
    let target = if d.target == d.owner {
        crate::i18n::tr(m::SAME_AS_OWNER).into_owned()
    } else if d.target_in_wallet {
        labelled(label_of(&d.target), &d.target.display(params))
    } else {
        outside_text(&d.target.display(params))
    };
    let mints = u64::from(d.max_mints);
    let mut rows = vec![
        (crate::i18n::tr("Name").into_owned(), d.name.clone()),
        (
            crate::i18n::tr("Decimals").into_owned(),
            d.decimals.to_string(),
        ),
        (
            crate::i18n::tr("Amount per mint").into_owned(),
            group_digits(d.amount_per_mint),
        ),
        (
            crate::i18n::tr("Number of mints").into_owned(),
            group_digits(mints),
        ),
        (
            crate::i18n::tr("Maximum supply").into_owned(),
            crate::i18n::tr_args(
                "{} × {} mints = {} {}",
                &[
                    group_digits(d.amount_per_mint).as_str(),
                    group_digits(mints).as_str(),
                    group_digits(d.amount_per_mint.saturating_mul(mints)).as_str(),
                    d.name.as_str(),
                ],
            ),
        ),
        (
            crate::i18n::tr("Changes later").into_owned(),
            crate::i18n::tr(if d.updatable {
                "Allowed"
            } else {
                "Not allowed"
            })
            .into_owned(),
        ),
    ];
    if !d.reference_hash.is_empty() {
        rows.push((
            crate::i18n::tr("IPFS hash").into_owned(),
            d.reference_hash.clone(),
        ));
    }
    rows.extend([
        (crate::i18n::tr("Owner").into_owned(), owner),
        (crate::i18n::tr("Mint to").into_owned(), target),
        (
            crate::i18n::tr("Creation fee").into_owned(),
            format!("{} RTM", group_digits(u64::from(d.fee_rtm))),
        ),
        (
            crate::i18n::tr("Network fee").into_owned(),
            format::amount_string(d.draft.miner_fee_sats),
        ),
    ]);
    IssueSheet {
        asset_id: context.to_owned(),
        kind: IssueKind::Create {
            name: d.name.clone(),
        },
        title: crate::i18n::tr_args("Create {}", &[d.name.as_str()]),
        rows: rows.into_iter().map(|(l, v)| (l.to_owned(), v)).collect(),
        note: crate::i18n::tr(m::ASSET_CREATE_NOTE).into_owned(),
        confirm: crate::i18n::tr(m::ASSET_CREATE_CONFIRM).into_owned(),
    }
}

/// The async results that come back through `VmResult::AssetCreate`.
#[derive(Debug)]
pub enum AssetCreateResult {
    /// The owner picker's rows landed.
    OwnerChoices(Result<Vec<AssetOwnerChoice>, CoreError>),
    /// The Settings > Services switch of the name check.
    NameCheck(bool),
    /// The switch was written (or not).
    NameCheckSaved(Result<(), CoreError>),
    /// The name list was refreshed (or the refresh ended without).
    NamesRefreshed,
    /// A name's status: for the Review press `press`, or (`None`) from the
    /// local list while typing.
    Name {
        /// The press that asked.
        press: Option<u64>,
        /// The name asked about.
        name: String,
        /// The answer.
        status: NameStatus,
    },
    /// The review's draft landed (or was refused).
    Draft {
        /// The press that asked.
        press: u64,
        /// Core's answer.
        res: Box<Result<AssetCreateDraft, CoreError>>,
    },
    /// The Confirm of a create landed (`send::land_confirm`, after the
    /// sheet's own results).
    Landed {
        /// The name it creates.
        name: String,
        /// How it ended.
        outcome: CreateOutcome,
        /// The refusal's words, when nothing else shows them.
        message: Option<String>,
    },
}

/// The name field's check (spec 4, A11 + A9), for the name as it stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NameState {
    /// Nothing known (the local list has no such name, or it was not asked).
    #[default]
    None,
    /// The local list, the explorer or the network has it: Review is off.
    Taken,
    /// The explorer answered at Review.
    Free,
    /// The explorer is off, down or slow.
    Unknown,
}

/// Review's press (spec 3.2, A9): the name's answer, then the draft.
#[derive(Clone, Debug)]
enum Press {
    /// Waiting for the name check; the request the press built.
    Name(AssetCreateRequest),
    /// Waiting for Core's draft.
    Draft,
}

/// What the screen shows; equal views are not written twice.
#[derive(Clone, Debug, PartialEq)]
struct View {
    name_error: String,
    name_note: String,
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
    first_scan: bool,
    in_flight: bool,
    refusal: String,
    fee_line: String,
    /// The form was emptied: the boxes' texts are written again.
    clears: u64,
    /// The outside-address box was emptied (the picker moved off it).
    outside_clears: u64,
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
    /// Why there are no rows (a watch-only wallet, S-R6).
    choices_refusal: String,
    owner_sel: Option<OwnerSel>,
    owner_open: bool,
    // The Mint-to picker (spec Q3): the owner is the default.
    target_sel: TargetSel,
    target_open: bool,
    outside_address: String,
    outside_confirmed: bool,
    /// The outside address the popup asks about (`None` = no popup): its
    /// confirm counts only for exactly this text.
    popup_for: Option<String>,
    // The name check (A11 + A9).
    /// The Settings switch, as last read (off until it is).
    name_check: bool,
    /// The switch's last position in Settings, while it is being written:
    /// what is out, and what to write after it when it moved again.
    name_check_out: Option<bool>,
    name_check_next: Option<bool>,
    name_state: NameState,
    /// The names the network refused as taken (S-E1) in this run.
    refused_names: HashSet<String>,
    // The review.
    /// Bumped by every Review press and by everything that ends one (an
    /// edit, leaving the form, a lock): an answer for an older count is
    /// dropped.
    press_no: u64,
    press: Option<Press>,
    /// The press that ended without its answers, until the AppVm takes it
    /// ([`Self::take_voided`]).
    voided: Option<u64>,
    /// Another send or mint is still out (its sheet was left): Review waits.
    frozen: bool,
    /// P6-X153: the wallet's first scan runs ([`Self::set_first_scan`]).
    first_scan: bool,
    refusal: String,
    fee_rtm: Option<u32>,
    clears: u64,
    outside_clears: u64,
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
            choices_refusal: String::new(),
            owner_sel: None,
            owner_open: false,
            target_sel: TargetSel::SameAsOwner,
            target_open: false,
            outside_address: String::new(),
            outside_confirmed: false,
            popup_for: None,
            name_check: false,
            name_check_out: None,
            name_check_next: None,
            name_state: NameState::None,
            refused_names: HashSet::new(),
            press_no: 0,
            press: None,
            voided: None,
            frozen: false,
            first_scan: false,
            refusal: String::new(),
            fee_rtm: None,
            clears: 0,
            outside_clears: 0,
            last_view: None,
        }
    }

    /// The network the outside-address check parses against. Another one
    /// empties the form (its rows and addresses are the old network's).
    pub fn set_network(&mut self, network: Chain) {
        if self.network != network {
            self.network = network;
            self.forget_wallet();
        }
    }

    /// The test door (production wiring uses the Core door from AppVm).
    pub fn set_door(&mut self, door: Arc<dyn AssetCreateDoor>) {
        self.door = Some(door);
    }

    /// Another wallet: nothing of the last one stays.
    pub fn forget_wallet(&mut self) {
        self.choices.clear();
        self.choices_refusal.clear();
        self.clear_form();
        self.name_check = false;
        self.refused_names.clear();
        self.fee_rtm = None;
    }

    /// The form as it opens (after a create went out, or may have).
    pub fn clear_form(&mut self) {
        self.void_press();
        for text in [
            &mut self.name,
            &mut self.decimals,
            &mut self.amount,
            &mut self.mints,
            &mut self.reference_hash,
        ] {
            text.clear();
        }
        self.updatable = false;
        self.owner_sel = (!self.choices.is_empty()).then_some(OwnerSel::Row(0));
        self.owner_open = false;
        self.target_open = false;
        self.set_target(TargetSel::SameAsOwner);
        self.name_state = NameState::None;
        self.refusal.clear();
        self.clears += 1;
    }

    // ── The fields ──
    //
    // An edit ends a Review press that is out: its draft is for the old
    // values.

    /// The name box changed. Returns whether the local list should be asked
    /// about the new name.
    pub fn name_edited(&mut self, text: &str) -> bool {
        if self.name == text {
            return false;
        }
        self.name = text.to_owned();
        self.name_state = if self.refused_names.contains(text) {
            NameState::Taken
        } else {
            NameState::None
        };
        self.edited();
        self.asks_local_list()
    }
    /// The decimals box changed.
    pub fn decimals_edited(&mut self, text: &str) {
        self.decimals = text.to_owned();
        self.edited();
    }
    /// The amount box changed.
    pub fn amount_edited(&mut self, text: &str) {
        self.amount = text.to_owned();
        self.edited();
    }
    /// The mints box changed.
    pub fn mints_edited(&mut self, text: &str) {
        self.mints = text.to_owned();
        self.edited();
    }
    /// The IPFS-hash box changed.
    pub fn reference_hash_edited(&mut self, text: &str) {
        self.reference_hash = text.to_owned();
        self.edited();
    }
    /// The `Allow changes later` toggle moved.
    pub fn updatable_set(&mut self, on: bool) {
        self.updatable = on;
        self.edited();
    }

    /// Something the draft is built from changed: a press that is out ends,
    /// and the last refusal may no longer hold.
    fn edited(&mut self) {
        self.void_press();
        self.refusal.clear();
    }

    /// The name is one the local list can answer for.
    fn asks_local_list(&self) -> bool {
        self.name_state == NameState::None
            && !self.name.is_empty()
            && name_error(&self.name).is_none()
    }

    // ── The owner picker (spec Q3) ──

    /// The door (the AppVm fires its calls, as it does for Tools — the
    /// results come back over `VmResult::AssetCreate`).
    #[must_use]
    pub fn door(&self) -> Option<&Arc<dyn AssetCreateDoor>> {
        self.door.as_ref()
    }

    /// The box toggled.
    pub fn owner_toggled(&mut self) {
        self.owner_open = !self.owner_open;
        self.target_open = false;
    }

    /// A row was picked.
    pub fn owner_picked(&mut self, row: i32) {
        let row = u32::try_from(row).ok();
        if let Some(i) = row.filter(|i| (*i as usize) < self.choices.len()) {
            self.owner_sel = Some(OwnerSel::Row(i));
            self.edited();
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
            self.edited();
        }
        self.owner_open = false;
    }

    // ── The Mint-to picker (spec Q3) ──

    /// The box toggled.
    pub fn target_toggled(&mut self) {
        self.target_open = !self.target_open;
        self.owner_open = false;
    }

    /// A row was picked: 0 = `Same as owner`, 1..=n a wallet address,
    /// n+1 = the outside-address row.
    pub fn target_picked(&mut self, row: i32) {
        let n = self.choices.len() as i32;
        let sel = if row == 0 {
            TargetSel::SameAsOwner
        } else if (1..=n).contains(&row) {
            TargetSel::Row((row - 1) as u32)
        } else if row == n + 1 {
            TargetSel::Other
        } else {
            self.target_sel
        };
        self.set_target(sel);
        self.edited();
        self.target_open = false;
    }

    /// The target moved: an outside address typed (and confirmed) before
    /// does not come back with its row.
    fn set_target(&mut self, sel: TargetSel) {
        if self.target_sel != sel {
            self.target_sel = sel;
            self.outside_address.clear();
            self.outside_confirmed = false;
            self.outside_clears += 1;
        }
        self.popup_for = None;
    }

    /// The outside address was edited: a change voids the confirmation and
    /// closes its popup. One of the wallet's own addresses is not "outside":
    /// its row is picked instead.
    pub fn outside_address_edited(&mut self, text: &str) {
        if text == self.outside_address {
            return;
        }
        self.outside_address = text.to_owned();
        self.outside_confirmed = false;
        self.popup_for = None;
        self.edited();
        if let Some(row) = self.own_row(text) {
            self.set_target(row);
        }
    }

    /// The wallet's own row an address text names (`None` = not one).
    fn own_row(&self, text: &str) -> Option<TargetSel> {
        let a = Address::parse(text.trim(), params_for(self.network)).ok()?;
        let row = self.choices.iter().position(|c| c.address == a)?;
        u32::try_from(row).ok().map(TargetSel::Row)
    }

    /// The outside address's live error (spec 4): parsed against the
    /// network's parameters; empty is not yet entered. Only an address a
    /// mint can pay to passes (Core's `resolve_target`: a key's address).
    #[must_use]
    pub fn outside_address_error(&self) -> Option<&'static str> {
        let text = self.outside_address.trim();
        if text.is_empty() {
            return None;
        }
        let params = params_for(self.network);
        if let Some(e) = m::address_error(text, params) {
            return Some(e);
        }
        match Address::parse(text, params) {
            Ok(Address::P2pkh(h)) if h.as_bytes().iter().any(|b| *b != 0) => None,
            _ => Some(m::ASSET_TARGET_ERROR),
        }
    }

    // ── The popup and the review (spec 4) ──

    /// `Cancel` on the outside-address popup.
    pub fn outside_popup_cancel(&mut self) {
        self.popup_for = None;
    }

    /// `Use this address` on the popup. True when it counts (the target is
    /// still the address the popup asked about): the press continues
    /// straight into the review (the AppVm re-calls `review_requested`).
    pub fn outside_popup_confirm(&mut self) -> bool {
        let asked = self.popup_for.take();
        let same =
            self.target_sel == TargetSel::Other && asked.is_some_and(|a| a == self.outside_address);
        if same {
            self.outside_confirmed = true;
        }
        same
    }

    /// The outside-address popup is up (Escape cancels it, like Cancel).
    #[must_use]
    pub fn popup_is_open(&self) -> bool {
        self.popup_for.is_some()
    }

    /// `Review`: the press's number when the form is valid and — for an
    /// outside target — confirmed (the name check is next); opens the
    /// warning popup instead when the outside address still needs
    /// confirming.
    #[must_use]
    pub fn review_requested(&mut self) -> Option<u64> {
        if !self.review_enabled() {
            return None;
        }
        let req = self.build_request()?;
        self.refusal.clear();
        if self.target_sel == TargetSel::Other && !self.outside_confirmed {
            self.popup_for = Some(self.outside_address.clone());
            return None;
        }
        self.press_no += 1;
        self.press = Some(Press::Name(req));
        Some(self.press_no)
    }

    /// The press that is out ends: its answers land stale.
    fn void_press(&mut self) {
        if self.press.take().is_some() {
            self.voided = Some(self.press_no);
            self.press_no += 1;
        }
    }

    /// The press that ended without its answers since the last call (the
    /// AppVm drops what waits for them).
    fn take_voided(&mut self) -> Option<u64> {
        self.voided.take()
    }

    /// A Review press is out (the name check or the draft).
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.press.is_some()
    }

    /// `press` is the one that is out.
    fn is_press(&self, press: u64) -> bool {
        self.press.is_some() && self.press_no == press
    }

    /// The form left the screen, or the wallet locked: the press ends, the
    /// popup and the open lists close.
    pub fn off_screen(&mut self) {
        self.popup_for = None;
        self.owner_open = false;
        self.target_open = false;
        self.void_press();
    }

    /// Escape on the form: an open list closes, else the popup cancels.
    /// False = nothing was open.
    fn close_top_layer(&mut self) -> bool {
        if self.owner_open || self.target_open {
            self.owner_open = false;
            self.target_open = false;
            return true;
        }
        self.popup_for.take().is_some()
    }

    /// Another send or mint is out (Review waits for its result).
    pub fn set_frozen(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    /// P6-X153: the wallet's first scan runs, so Core refuses the create
    /// (`CoreError::FirstScanPending`): Review is off and says why.
    pub fn set_first_scan(&mut self, on: bool) {
        self.first_scan = on;
    }

    /// Review stays off while any field is bad (card item 2): all of them
    /// entered and valid, an owner picked, an outside target valid, the name
    /// not known as taken — and nothing out.
    #[must_use]
    pub fn review_enabled(&self) -> bool {
        self.press.is_none()
            && !self.frozen
            && !self.first_scan
            && self.name_state != NameState::Taken
            && self.build_request().is_some()
    }

    /// The live field errors (None = not yet entered, not an error).
    #[must_use]
    pub fn name_error(&self) -> Option<&'static str> {
        name_error(&self.name)
            .or_else(|| (self.name_state == NameState::Taken).then_some(m::ASSET_NAME_TAKEN))
    }
    /// The line under the name that is not an error: what Review found out
    /// ("" = none).
    #[must_use]
    pub fn name_note(&self) -> &'static str {
        match self.name_state {
            NameState::Free => m::ASSET_NAME_FREE,
            NameState::Unknown => m::ASSET_NAME_UNKNOWN,
            NameState::None | NameState::Taken => "",
        }
    }
    /// The amount box's live error.
    #[must_use]
    pub fn amount_error(&self) -> Option<&'static str> {
        amount_error(&self.amount)
    }
    /// The mints box's live error.
    #[must_use]
    pub fn mints_error(&self) -> Option<&'static str> {
        mints_error(&self.mints)
    }
    /// The decimals box's live error.
    #[must_use]
    pub fn decimals_error(&self) -> Option<&'static str> {
        decimals_error(&self.decimals)
    }
    /// The IPFS-hash box's live error.
    #[must_use]
    pub fn ref_hash_error(&self) -> Option<&'static str> {
        ref_hash_error(&self.reference_hash)
    }

    /// The live maximum-supply line (spec 4 / Q1).
    #[must_use]
    pub fn max_supply_line(&self) -> String {
        max_supply_line(&self.name, &self.amount, &self.mints)
    }

    /// The [`AssetCreateRequest`] the review fires (card item 4); `None`
    /// while anything is missing or bad, so no value the user never entered
    /// reaches a draft.
    #[must_use]
    pub fn build_request(&self) -> Option<AssetCreateRequest> {
        let params = params_for(self.network);
        if self.name.is_empty() || name_error(&self.name).is_some() {
            return None;
        }
        if self.ref_hash_error().is_some() {
            return None;
        }
        let row = |i: u32| {
            self.choices
                .get(i as usize)
                .map(|c| c.address.display(params))
        };
        let owner = match self.owner_sel? {
            OwnerSel::New => OwnerChoice::New,
            OwnerSel::Row(i) => OwnerChoice::Address(row(i)?),
        };
        let target = match self.target_sel {
            TargetSel::SameAsOwner => TargetChoice::SameAsOwner,
            TargetSel::Row(i) => TargetChoice::Address(row(i)?),
            TargetSel::Other => {
                let a = self.outside_address.trim();
                if a.is_empty() || self.outside_address_error().is_some() {
                    return None;
                }
                TargetChoice::Address(a.to_owned())
            }
        };
        Some(AssetCreateRequest {
            name: self.name.clone(),
            decimals: decimals_value(&self.decimals)?,
            amount_per_mint: amount_value(&self.amount)?,
            max_mints: mints_value(&self.mints)?,
            updatable: self.updatable,
            reference_hash: self.reference_hash.clone(),
            owner,
            target,
        })
    }

    // ── The answers ──

    /// The owner rows landed: a picked row stays picked by its ADDRESS (a
    /// new receive address moves the rows under it); one that is gone falls
    /// back to the default. A refusal (a watch-only wallet) shows on the
    /// form.
    fn set_choices(&mut self, res: Result<Vec<AssetOwnerChoice>, CoreError>) {
        let choices = match res {
            Ok(c) => c,
            Err(e) => {
                self.void_press();
                self.choices.clear();
                self.owner_sel = None;
                if matches!(self.target_sel, TargetSel::Row(_)) {
                    self.set_target(TargetSel::SameAsOwner);
                }
                self.choices_refusal = m::asset_draft_refusal(&e);
                return;
            }
        };
        let moved = |old: u32| {
            let a = &self.choices.get(old as usize)?.address;
            let new = choices.iter().position(|c| c.address == *a)?;
            u32::try_from(new).ok()
        };
        // The default is the first row ("Your first address").
        let default_owner = (!choices.is_empty()).then_some(OwnerSel::Row(0));
        let owner = match self.owner_sel {
            Some(OwnerSel::Row(i)) => moved(i).map(OwnerSel::Row).or(default_owner),
            Some(OwnerSel::New) if choices.iter().any(|c| !c.imported) => Some(OwnerSel::New),
            _ => default_owner,
        };
        let target = match self.target_sel {
            TargetSel::Row(i) => moved(i).map_or(TargetSel::SameAsOwner, TargetSel::Row),
            other => other,
        };
        self.choices = choices;
        self.choices_refusal.clear();
        self.owner_sel = owner;
        let own = match target {
            TargetSel::Other => self.own_row(&self.outside_address),
            _ => None,
        };
        self.set_target(own.unwrap_or(target));
    }

    /// A name's status from the local list, while typing: only for the name
    /// that still stands, and only "taken" says anything.
    fn local_name_status(&mut self, name: &str, status: NameStatus) {
        if status == NameStatus::Taken && name == self.name {
            self.name_state = NameState::Taken;
            self.void_press();
        }
    }

    /// Review's answer about the name: the request to draft now, or `None`
    /// (taken, or the press is no longer out).
    fn review_name_status(&mut self, press: u64, status: NameStatus) -> Option<AssetCreateRequest> {
        if !self.is_press(press) {
            return None;
        }
        let Some(Press::Name(req)) = self.press.clone() else {
            return None;
        };
        self.name_state = match status {
            NameStatus::Taken => NameState::Taken,
            NameStatus::Free => NameState::Free,
            NameStatus::Unknown => NameState::Unknown,
        };
        if status == NameStatus::Taken {
            self.press = None;
            return None;
        }
        self.press = Some(Press::Draft);
        Some(req)
    }

    /// The network refused `name` as taken (S-E1).
    fn refused_as_taken(&mut self, name: &str) {
        self.refused_names.insert(name.to_owned());
        if self.name == name {
            self.name_state = NameState::Taken;
        }
    }

    // ── The view ──

    fn imported_warning(&self) -> String {
        match self.owner_sel {
            Some(OwnerSel::Row(i)) if self.choices.get(i as usize).is_some_and(|c| c.imported) => {
                crate::i18n::tr(m::ASSET_IMPORTED_OWNER_WARNING).into_owned()
            }
            _ => String::new(),
        }
    }

    /// The owner box's two lines (title, short address).
    fn owner_box(&self) -> (String, String) {
        let params = params_for(self.network);
        match self.owner_sel {
            Some(OwnerSel::New) => (
                crate::i18n::tr(m::NEW_ADDRESS_LABEL).into_owned(),
                String::new(),
            ),
            Some(OwnerSel::Row(i)) => self.choices.get(i as usize).map_or_else(
                || (String::new(), String::new()),
                |c| {
                    let addr = c.address.display(params);
                    let title = c.label.clone().unwrap_or_else(|| short_address(&addr));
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
                (crate::i18n::tr(m::SAME_AS_OWNER).into_owned(), short)
            }
            TargetSel::Row(i) => self.choices.get(i as usize).map_or_else(
                || (String::new(), String::new()),
                |c| {
                    let addr = c.address.display(params);
                    let title = c.label.clone().unwrap_or_else(|| short_address(&addr));
                    (title, short_address(&addr))
                },
            ),
            TargetSel::Other => (
                crate::i18n::tr(m::OUTSIDE_ROW_LABEL).into_owned(),
                short_address(&self.outside_address),
            ),
        }
    }

    /// The Mint-to list's rows: `Same as owner`, the wallet addresses,
    /// then the outside-address row (spec Q3).
    fn target_rows(&self) -> Vec<String> {
        let params = params_for(self.network);
        let mut rows = vec![crate::i18n::tr(m::SAME_AS_OWNER).into_owned()];
        rows.extend(self.choices.iter().map(|c| choice_row(c, params)));
        rows.push(crate::i18n::tr(m::OUTSIDE_ROW_LABEL).into_owned());
        rows
    }

    fn view(&self) -> View {
        let (owner_title, owner_short) = self.owner_box();
        let (target_title, target_short) = self.target_box();
        let params = params_for(self.network);
        View {
            name_error: self.name_error().unwrap_or_default().to_owned(),
            name_note: self.name_note().to_owned(),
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
            popup_open: self.popup_is_open(),
            review_enabled: self.review_enabled(),
            first_scan: self.first_scan,
            in_flight: self.in_flight(),
            refusal: if self.refusal.is_empty() {
                self.choices_refusal.clone()
            } else {
                self.refusal.clone()
            },
            fee_line: self.fee_rtm.map(m::asset_fee_line).unwrap_or_default(),
            clears: self.clears,
            outside_clears: self.outside_clears,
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
    let was = vm.last_view.replace(v.clone());
    // The boxes keep their own text; it is written only when the form
    // empties them.
    let (clears, outside_clears) = was.map_or((0, 0), |w| (w.clears, w.outside_clears));
    if v.clears != clears {
        g.set_name_text(SharedString::default());
        g.set_decimals_text(SharedString::default());
        g.set_amount_text(SharedString::default());
        g.set_mints_text(SharedString::default());
        g.set_reference_hash_text(SharedString::default());
    }
    if v.outside_clears != outside_clears {
        g.set_outside_text(SharedString::default());
    }
    g.set_name_error(SharedString::from(crate::i18n::tr_dyn(&v.name_error)));
    g.set_name_note(SharedString::from(crate::i18n::tr_dyn(&v.name_note)));
    g.set_decimals_error(SharedString::from(crate::i18n::tr_dyn(&v.decimals_error)));
    g.set_amount_error(SharedString::from(crate::i18n::tr_dyn(&v.amount_error)));
    g.set_mints_error(SharedString::from(crate::i18n::tr_dyn(&v.mints_error)));
    g.set_ref_hash_error(SharedString::from(crate::i18n::tr_dyn(&v.ref_hash_error)));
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
    g.set_outside_error(SharedString::from(crate::i18n::tr_dyn(&v.outside_error)));
    g.set_outside_done(v.outside_done);
    g.set_popup_open(v.popup_open);
    g.set_review_enabled(v.review_enabled);
    g.set_off_reason(super::messages::while_first_scan(
        v.first_scan,
        super::messages::FIRST_SCAN_CREATE,
    ));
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
    /// are not written twice), and drop what still waits for a press that
    /// ended.
    pub(super) fn sync_asset_create(&mut self) {
        if let Some(press) = self.asset_create.take_voided() {
            self.drop_create_context(press);
            self.stop_create_explorer();
        }
        self.asset_create
            .set_frozen(self.left_while_sending || self.assets.in_flight());
        sync_to_global(&self.app, &mut self.asset_create);
    }

    /// Press `press` opens no sheet any more (a sheet already showing
    /// something else is not touched).
    fn drop_create_context(&self, press: u64) {
        if let Some(r) = &self.asset_review {
            r.lock()
                .unwrap_or_else(|p| p.into_inner())
                .drop_issue(&press_context(press));
        }
    }

    fn stop_create_explorer(&self) {
        if let Some(door) = self.asset_create.door() {
            door.stop_explorer();
        }
    }

    /// Entering the form: load the owner rows (the picker defaults to the
    /// first row when they land) and, with the name check on, refresh the
    /// name list behind it; write the view once.
    pub(super) fn enter_asset_create(&mut self) {
        if let Some(door) = self.asset_create.door().cloned() {
            let tx = self.results_tx.clone();
            door.owner_choices(Box::new(move |res| {
                let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::OwnerChoices(res)));
            }));
        }
        self.read_name_check();
        self.sync_asset_create();
    }

    /// Read the Settings > Services switch of the name check.
    pub(super) fn read_name_check(&mut self) {
        if let Some(door) = self.asset_create.door().cloned() {
            let tx = self.results_tx.clone();
            door.name_check_enabled(Box::new(move |on| {
                let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::NameCheck(on)));
            }));
        }
    }

    /// The Settings > Services switch moved: written at once, one write at a
    /// time (the last position wins). Off holds from this press on.
    pub fn set_name_check(&mut self, on: bool) {
        if !on {
            self.asset_create.name_check = false;
            self.stop_create_explorer();
        }
        if self.asset_create.name_check_out.is_some() {
            self.asset_create.name_check_next = Some(on);
            return;
        }
        let Some(door) = self.asset_create.door().cloned() else {
            return;
        };
        self.asset_create.name_check_out = Some(on);
        let tx = self.results_tx.clone();
        door.set_name_check(
            on,
            Box::new(move |res| {
                let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::NameCheckSaved(
                    res,
                )));
            }),
        );
    }

    /// The switch was written: the next position goes out, or the one Core
    /// holds now is read back (a refused write shows the old one again).
    fn name_check_saved(&mut self, res: Result<(), CoreError>) {
        self.asset_create.name_check_out = None;
        if let Some(next) = self.asset_create.name_check_next.take() {
            self.set_name_check(next);
            return;
        }
        if let Err(e) = res {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: m::settings_save_failed(&e).into_owned(),
                sticky: false,
            });
        }
        self.read_name_check();
    }

    /// The form is off the screen (another screen, the lock): its press ends
    /// and nothing keeps asking the explorer for it.
    pub(super) fn asset_create_off_screen(&mut self) {
        self.asset_create.off_screen();
        self.stop_create_explorer();
        self.sync_asset_create();
    }

    /// The lock takes the form off the screen; the fields stay (the unlock
    /// comes back to them).
    pub(super) fn asset_create_on_lock(&mut self) {
        self.asset_create_off_screen();
    }

    /// Another wallet: the form starts over.
    pub(super) fn asset_create_forget_wallet(&mut self) {
        self.asset_create.forget_wallet();
        self.sync_asset_create();
    }

    /// Ask the local list about the name as it stands.
    fn ask_local_name(&mut self) {
        let Some(door) = self.asset_create.door().cloned() else {
            return;
        };
        let name = self.asset_create.name.clone();
        let tx = self.results_tx.clone();
        door.name_status(
            name.clone(),
            false,
            Box::new(move |status| {
                let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::Name {
                    press: None,
                    name,
                    status,
                }));
            }),
        );
    }

    /// Review's name is not taken as far as anyone knows: draft it. The
    /// shared sheet waits for this press's draft, and for nothing else.
    fn draft_asset_create(&mut self, press: u64, req: AssetCreateRequest) {
        let Some(door) = self.asset_create.door().cloned() else {
            return;
        };
        if let Some(send_vm) = &self.send_vm {
            send_vm
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .asset_send_started();
        }
        if let Some(r) = &self.asset_review {
            r.lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_issue(&press_context(press));
        }
        let tx = self.results_tx.clone();
        door.draft(
            req,
            Box::new(move |res| {
                let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::Draft {
                    press,
                    res: Box::new(res),
                }));
            }),
        );
    }

    /// A card door result (from [`AppVm::pump_results`]).
    pub(super) fn apply_asset_create_result(&mut self, r: AssetCreateResult) {
        match r {
            AssetCreateResult::OwnerChoices(res) => self.asset_create.set_choices(res),
            AssetCreateResult::NameCheck(on) => {
                // A switch being written shows its own position.
                if self.asset_create.name_check_out.is_none() {
                    self.asset_create.name_check = on;
                    self.app
                        .global::<crate::Settings>()
                        .set_services_name_check(on);
                    // P6-X105: the onboarding services screen carries the
                    // same switch — keep its card in step too.
                    self.app
                        .global::<crate::OnboardingServices>()
                        .set_name_check(on);
                }
                if self.asset_create.name_check
                    && self.router.current() == Screen::AssetCreate
                    && let Some(door) = self.asset_create.door().cloned()
                {
                    let tx = self.results_tx.clone();
                    door.names_refresh(Box::new(move || {
                        let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::NamesRefreshed));
                    }));
                }
            }
            AssetCreateResult::NameCheckSaved(res) => self.name_check_saved(res),
            AssetCreateResult::NamesRefreshed => {
                if self.asset_create.asks_local_list() {
                    self.ask_local_name();
                }
            }
            AssetCreateResult::Name {
                press: None,
                name,
                status,
            } => self.asset_create.local_name_status(&name, status),
            AssetCreateResult::Name {
                press: Some(press),
                status,
                ..
            } => {
                if let Some(req) = self.asset_create.review_name_status(press, status) {
                    self.draft_asset_create(press, req);
                }
            }
            AssetCreateResult::Draft { press, res } => self.apply_create_draft(press, *res),
            AssetCreateResult::Landed {
                name,
                outcome,
                message,
            } => self.create_landed(&name, outcome, message),
        }
        self.sync_asset_create();
    }

    /// A create's draft landed: it opens the review sheet when the press
    /// that asked is still the one out and the form is still on the screen;
    /// a refusal shows on the form.
    fn apply_create_draft(&mut self, press: u64, res: Result<AssetCreateDraft, CoreError>) {
        if !self.asset_create.is_press(press) {
            // The press ended (an edit, a lock, another screen): its context
            // went with it.
            return;
        }
        self.asset_create.press = None;
        let d = match res {
            Ok(d) => d,
            Err(e) => {
                self.drop_create_context(press);
                self.asset_create.refusal = m::asset_draft_refusal(&e);
                return;
            }
        };
        self.asset_create.fee_rtm = Some(d.fee_rtm);
        let context = press_context(press);
        let Some(r) = self.asset_review.clone() else {
            return;
        };
        let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
        if rg.issue_asset_id() != Some(context.as_str())
            || rg.confirming()
            || rg.building()
            || self.left_while_sending
            || self.router.current() != Screen::AssetCreate
        {
            rg.drop_issue(&context);
            return;
        }
        self.router.navigate(Screen::SendReview);
        rg.set_issue(create_sheet(
            &context,
            &d,
            &self.asset_create.choices,
            params_for(self.asset_create.network),
        ));
        rg.set_draft(d.draft);
        send::sync_review(&self.app, &mut rg);
        drop(rg);
        self.spend_sheet_opened(); // P6-V19b
    }

    /// A create's Confirm landed (after the sheet's own results): sent, the
    /// form empties and the Assets list shows it; taken (S-E1), the fields
    /// stay and the name shows as taken; unknown, the form empties, so the
    /// same create is not one press away again.
    fn create_landed(&mut self, name: &str, outcome: CreateOutcome, message: Option<String>) {
        match outcome {
            CreateOutcome::Sent | CreateOutcome::Unknown => {
                if self.asset_create.name == name {
                    self.asset_create.clear_form();
                }
            }
            CreateOutcome::Taken => self.asset_create.refused_as_taken(name),
            CreateOutcome::NotSent => {}
        }
        let on_form = self.router.current() == Screen::AssetCreate;
        let fields_stay = matches!(outcome, CreateOutcome::Taken | CreateOutcome::NotSent);
        match message {
            Some(message) if on_form && fields_stay => self.asset_create.refusal = message,
            Some(message) => {
                // P6-L2: by the outcome too; the sentence is in the user's language.
                let sticky = outcome == CreateOutcome::Unknown || is_send_caveat(&message);
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message,
                    sticky,
                });
            }
            None => {}
        }
        let to_list = outcome == CreateOutcome::Sent && !self.lock_screen_up()
            || outcome == CreateOutcome::Unknown && on_form;
        if to_list {
            self.router.reset_to_home_then(Screen::Assets);
            self.enter_screen(Screen::Assets);
        }
    }

    /// Escape on the form: an open list closes, then the outside-address
    /// popup cancels (one layer at a time — the next press goes back).
    pub(super) fn asset_create_escape(&mut self) -> bool {
        if self.router.current() != Screen::AssetCreate || !self.asset_create.close_top_layer() {
            return false;
        }
        self.sync_asset_create();
        true
    }

    // ── The screen's callbacks (the wire below lands them here) ──

    /// The name box changed.
    pub fn asset_create_name_edited(&mut self, text: &str) {
        if self.asset_create.name_edited(text) {
            self.ask_local_name();
        }
        self.sync_asset_create();
    }

    /// The decimals box changed.
    pub fn asset_create_decimals_edited(&mut self, text: &str) {
        self.asset_create.decimals_edited(text);
        self.sync_asset_create();
    }

    /// The amount box changed.
    pub fn asset_create_amount_edited(&mut self, text: &str) {
        self.asset_create.amount_edited(text);
        self.sync_asset_create();
    }

    /// The mints box changed.
    pub fn asset_create_mints_edited(&mut self, text: &str) {
        self.asset_create.mints_edited(text);
        self.sync_asset_create();
    }

    /// The IPFS-hash box changed.
    pub fn asset_create_reference_hash_edited(&mut self, text: &str) {
        self.asset_create.reference_hash_edited(text);
        self.sync_asset_create();
    }

    /// The `Allow changes later` toggle moved.
    pub fn asset_create_updatable_set(&mut self, on: bool) {
        self.asset_create.updatable_set(on);
        self.sync_asset_create();
    }

    /// The owner box was pressed.
    pub fn asset_create_owner_toggled(&mut self) {
        self.asset_create.owner_toggled();
        self.sync_asset_create();
    }

    /// An owner row was picked.
    pub fn asset_create_owner_picked(&mut self, row: i32) {
        self.asset_create.owner_picked(row);
        self.sync_asset_create();
    }

    /// `New address` was pressed.
    pub fn asset_create_new_address_pressed(&mut self) {
        self.asset_create.new_address_pressed();
        self.sync_asset_create();
    }

    /// The Mint-to box was pressed.
    pub fn asset_create_target_toggled(&mut self) {
        self.asset_create.target_toggled();
        self.sync_asset_create();
    }

    /// A Mint-to row was picked.
    pub fn asset_create_target_picked(&mut self, row: i32) {
        self.asset_create.target_picked(row);
        self.sync_asset_create();
    }

    /// The outside-address box changed.
    pub fn asset_create_outside_address_edited(&mut self, text: &str) {
        self.asset_create.outside_address_edited(text);
        self.sync_asset_create();
    }

    /// The popup's `Cancel`.
    pub fn asset_create_popup_cancel(&mut self) {
        self.asset_create.outside_popup_cancel();
        self.sync_asset_create();
    }

    /// The popup's `Use this address`: the press continues straight into
    /// the review (spec Q3), when the address is still the one it asked
    /// about.
    pub fn asset_create_popup_confirm(&mut self) {
        if self.asset_create.outside_popup_confirm() {
            self.asset_create_review_requested();
        }
        self.sync_asset_create();
    }

    /// `Review`: the name is checked once (the explorer only with the
    /// setting on), then drafted.
    pub fn asset_create_review_requested(&mut self) {
        let pressed = self.asset_create.review_requested();
        if let Some(press) = pressed
            && let Some(door) = self.asset_create.door().cloned()
        {
            // The list refresh is not worth waiting behind.
            door.stop_explorer();
            let name = self.asset_create.name.clone();
            let tx = self.results_tx.clone();
            door.name_status(
                name.clone(),
                self.asset_create.name_check,
                Box::new(move |status| {
                    let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::Name {
                        press: Some(press),
                        name,
                        status,
                    }));
                }),
            );
        }
        // Invalid, or the outside popup just opened: sync either way.
        self.sync_asset_create();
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
    use rl_core::Params;
    use rl_core::api::{Draft, DraftId};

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
        assert_eq!(
            amount_error("99999999999999999999"),
            Some(m::ASSET_AMOUNT_ERROR)
        );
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
        assert_eq!(
            ref_hash_error(&"q".repeat(129)),
            Some(m::ASSET_REF_HASH_ERROR)
        );
        // Core counts bytes: 64 two-byte letters fit, 65 do not.
        assert_eq!(ref_hash_error(&"é".repeat(64)), None);
        assert_eq!(
            ref_hash_error(&"é".repeat(65)),
            Some(m::ASSET_REF_HASH_ERROR)
        );
    }

    #[test]
    fn max_supply_line_live() {
        assert_eq!(
            max_supply_line("", "1000", "3"),
            "Maximum supply: 1000 × 3 mints = 3000"
        );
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
        assert_eq!(max_supply_line("X", "21000000001", "1"), "", "over the cap");
    }

    // Mainnet addresses (the VM's default network): hash bytes 1, 2, 3 and 4.
    const A1: &str = "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ";
    const A2: &str = "R9ToqQZmi4Xrqxc8sPENoEL6keJAUrARpy";
    const A3: &str = "R9Z7iMQWmBQ1ESE74zMW9aq3kLDSoaTixz";
    const OUT: &str = "R9eRbJFFpJG9cur5GbUdVwKzk28j8FG19V";

    fn addr(a: &str) -> Address {
        Address::parse(a, &Params::MAINNET).expect("test vector")
    }

    fn choice(a: &str, label: Option<&str>, imported: bool) -> AssetOwnerChoice {
        AssetOwnerChoice {
            address: addr(a),
            label: label.map(str::to_owned),
            first: label.is_some_and(|l| l == crate::vm::tools::FIRST_ADDRESS),
            imported,
        }
    }

    fn wallet() -> Vec<AssetOwnerChoice> {
        vec![
            choice(A1, Some("Your first address"), false),
            choice(A2, Some("Backup wallet"), true),
            choice(A3, None, false),
        ]
    }

    /// The whole form, on a wallet with three rows.
    fn filled() -> AssetCreateVm {
        let mut vm = AssetCreateVm::new();
        vm.set_choices(Ok(wallet()));
        let _ = vm.name_edited("RLTEST.5");
        vm.decimals_edited("2");
        vm.amount_edited("1000");
        vm.mints_edited("3");
        assert!(vm.review_enabled());
        vm
    }

    /// The outside row picked and `a` typed there.
    fn outside(vm: &mut AssetCreateVm, a: &str) {
        let row = vm.choices.len() as i32 + 1;
        vm.target_picked(row);
        assert_eq!(vm.target_sel, TargetSel::Other);
        vm.outside_address_edited(a);
    }

    fn confirm_popup(vm: &mut AssetCreateVm) {
        assert_eq!(vm.review_requested(), None, "the popup asks first");
        assert!(vm.popup_is_open());
        assert!(vm.outside_popup_confirm());
    }

    #[test]
    fn request_maps_the_form() {
        let mut vm = filled();
        vm.reference_hash_edited("ipfs://x");
        vm.updatable_set(true);
        vm.owner_picked(1);
        outside(&mut vm, OUT);
        let req = vm.build_request().expect("whole");
        assert_eq!(req.name, "RLTEST.5");
        assert_eq!(req.decimals, 2);
        assert_eq!(req.amount_per_mint, 1000);
        assert_eq!(req.max_mints, 3);
        assert!(req.updatable);
        assert_eq!(req.reference_hash, "ipfs://x");
        assert_eq!(req.owner, OwnerChoice::Address(A2.to_owned()));
        assert_eq!(req.target, TargetChoice::Address(OUT.to_owned()));
        // The other choices: a new owner, the owner itself, a wallet row.
        vm.new_address_pressed();
        vm.target_picked(0);
        let req = vm.build_request().expect("whole");
        assert_eq!(req.owner, OwnerChoice::New);
        assert_eq!(req.target, TargetChoice::SameAsOwner);
        vm.target_picked(3);
        let req = vm.build_request().expect("whole");
        assert_eq!(req.target, TargetChoice::Address(A3.to_owned()));
    }

    /// Nothing the user never entered becomes a value: each box alone keeps
    /// Review off while it is empty or bad.
    #[test]
    fn review_off_while_any_field_is_empty_or_bad() {
        type Edit = fn(&mut AssetCreateVm, &str);
        let name: Edit = |vm, t| {
            let _ = vm.name_edited(t);
        };
        let boxes: [(&str, Edit, &[&str]); 4] = [
            ("name", name, &["", "ab", "RTM"]),
            (
                "decimals",
                AssetCreateVm::decimals_edited,
                &["", "9", "x", "256"],
            ),
            (
                "amount",
                AssetCreateVm::amount_edited,
                &["", "0", "21000000001", "1.5"],
            ),
            (
                "mints",
                AssetCreateVm::mints_edited,
                &["", "0", "65536", "4294967297"],
            ),
        ];
        for (what, edit, bad) in boxes {
            for text in bad {
                let mut vm = filled();
                edit(&mut vm, text);
                assert!(!vm.review_enabled(), "{what} {text:?}");
                assert!(vm.build_request().is_none(), "{what} {text:?}");
                assert_eq!(vm.review_requested(), None, "{what} {text:?}");
            }
        }
        let mut vm = filled();
        vm.reference_hash_edited(&"q".repeat(129));
        assert!(!vm.review_enabled(), "a long hash");
        // An outside target that is empty or not payable: off.
        for bad in ["", "nope"] {
            let mut vm = filled();
            outside(&mut vm, bad);
            assert!(!vm.review_enabled(), "outside {bad:?}");
        }
        // No owner (the rows have not landed).
        let mut vm = filled();
        vm.owner_sel = None;
        assert!(!vm.review_enabled());
    }

    /// Core pays mints to a key's address only: a script address, the zero
    /// hash and another network's address are refused on the form.
    #[test]
    fn an_outside_address_no_mint_can_pay_is_refused_locally() {
        let mut vm = filled();
        for (bad, says) in [
            (
                "7SVxdgcMR1HAUQrMbKTE7MrY4m3NmuyV5U",
                Some(m::ASSET_TARGET_ERROR),
            ),
            (
                "R9HC5WtHbpoa51NCUAz86XLCmGTbkf45NT",
                Some(m::ASSET_TARGET_ERROR),
            ),
            ("yLQkj9a5TNjotA96dLkkEuc67JzLvi9DbJ", None),
            ("nope", None),
        ] {
            outside(&mut vm, bad);
            let e = vm.outside_address_error();
            assert!(e.is_some(), "{bad}");
            if says.is_some() {
                assert_eq!(e, says, "{bad}");
            }
            assert!(!vm.review_enabled(), "{bad}");
            vm.target_picked(0);
        }
        outside(&mut vm, OUT);
        assert_eq!(vm.outside_address_error(), None);
    }

    #[test]
    fn review_fires_the_request_and_the_popup_gates_the_outside() {
        let mut vm = filled();
        outside(&mut vm, OUT);
        // Unconfirmed: the popup opens, nothing fires.
        assert_eq!(vm.review_requested(), None);
        assert!(vm.popup_is_open());
        // Cancel: still gated.
        vm.outside_popup_cancel();
        assert!(!vm.popup_is_open());
        assert_eq!(vm.review_requested(), None);
        assert!(vm.popup_is_open());
        // Confirm: the press continues and the request fires.
        assert!(vm.outside_popup_confirm());
        assert!(vm.review_requested().is_some());
        assert!(!vm.popup_is_open());
        assert!(vm.in_flight());
        assert!(!vm.review_enabled(), "one press at a time");
        assert_eq!(vm.review_requested(), None);
    }

    /// The confirm is for one address: an edit (also to the same length) and
    /// a move of the picker away and back both ask again.
    #[test]
    fn an_edit_or_a_moved_row_takes_the_confirm_back() {
        let mut vm = filled();
        outside(&mut vm, OUT);
        confirm_popup(&mut vm);
        assert!(vm.outside_confirmed);
        vm.outside_address_edited(&format!("{OUT} "));
        assert!(!vm.outside_confirmed, "an edit");
        assert_eq!(vm.review_requested(), None);
        assert!(vm.popup_is_open(), "asked again");

        for away in [0, 1] {
            let mut vm = filled();
            outside(&mut vm, OUT);
            confirm_popup(&mut vm);
            vm.target_picked(away);
            let row = vm.choices.len() as i32 + 1;
            vm.target_picked(row);
            assert!(!vm.outside_confirmed, "away to {away} and back");
            assert!(!vm.review_enabled(), "the box is empty again");
            vm.outside_address_edited(OUT);
            assert_eq!(vm.review_requested(), None);
            assert!(vm.popup_is_open(), "asked again");
        }
    }

    /// The popup's answer counts only for the address it asked about, and an
    /// edit or a moved row behind it closes it.
    #[test]
    fn the_popup_is_bound_to_its_address() {
        let mut vm = filled();
        outside(&mut vm, OUT);
        assert_eq!(vm.review_requested(), None);
        vm.outside_address_edited("R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaa");
        assert!(!vm.popup_is_open(), "an edit closes it");
        assert!(!vm.outside_popup_confirm(), "nothing to confirm");
        assert!(!vm.outside_confirmed);

        let mut vm = filled();
        outside(&mut vm, OUT);
        assert_eq!(vm.review_requested(), None);
        vm.target_picked(1);
        assert!(!vm.popup_is_open(), "a moved row closes it");
        assert!(!vm.outside_popup_confirm());

        // Whatever is in the box then, only the asked text is confirmed.
        let mut vm = filled();
        outside(&mut vm, OUT);
        assert_eq!(vm.review_requested(), None);
        vm.outside_address = "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ".to_owned();
        assert!(!vm.outside_popup_confirm());
        assert!(!vm.outside_confirmed);
    }

    /// One of the wallet's own addresses typed outside is that row (the
    /// popup's "can't see or move them" would be wrong), also when the rows
    /// land after it.
    #[test]
    fn an_own_address_typed_outside_is_its_row() {
        let mut vm = filled();
        outside(&mut vm, A2);
        assert_eq!(vm.target_sel, TargetSel::Row(1));
        assert!(vm.review_requested().is_some(), "no popup");

        let mut vm = filled();
        vm.set_choices(Ok(vec![choice(A1, Some("Your first address"), false)]));
        outside(&mut vm, A3);
        assert_eq!(vm.target_sel, TargetSel::Other);
        vm.set_choices(Ok(wallet()));
        assert_eq!(vm.target_sel, TargetSel::Row(2));
    }

    /// The rows move under a pick: it stays on its address; one that is gone
    /// falls back to the default.
    #[test]
    fn a_pick_stays_on_its_address_when_the_rows_move() {
        let mut vm = filled();
        vm.owner_picked(1);
        vm.target_picked(3);
        let mut moved = wallet();
        moved.insert(1, choice(OUT, Some("New one"), false));
        vm.set_choices(Ok(moved));
        let req = vm.build_request().expect("whole");
        assert_eq!(req.owner, OwnerChoice::Address(A2.to_owned()));
        assert_eq!(req.target, TargetChoice::Address(A3.to_owned()));
        vm.set_choices(Ok(vec![choice(A1, Some("Your first address"), false)]));
        assert_eq!(vm.owner_sel, Some(OwnerSel::Row(0)));
        assert_eq!(vm.target_sel, TargetSel::SameAsOwner);
    }

    /// An edit ends the press that is out: its answers land stale, and what
    /// waits for them is told so once.
    #[test]
    fn an_edit_ends_the_press_that_is_out() {
        type Edit = fn(&mut AssetCreateVm);
        let edits: [(&str, Edit); 9] = [
            ("name", |vm| {
                let _ = vm.name_edited("OTHER");
            }),
            ("decimals", |vm| vm.decimals_edited("3")),
            ("amount", |vm| vm.amount_edited("7")),
            ("mints", |vm| vm.mints_edited("9")),
            ("hash", |vm| vm.reference_hash_edited("x")),
            ("toggle", |vm| vm.updatable_set(true)),
            ("owner", |vm| vm.owner_picked(1)),
            ("new address", AssetCreateVm::new_address_pressed),
            ("target", |vm| vm.target_picked(1)),
        ];
        for (what, edit) in edits {
            let mut vm = filled();
            let press = vm.review_requested().expect("pressed");
            assert!(
                vm.review_name_status(press, NameStatus::Free).is_some(),
                "{what}"
            );
            edit(&mut vm);
            assert!(!vm.in_flight(), "{what}");
            assert!(!vm.is_press(press), "{what}");
            assert_eq!(vm.take_voided(), Some(press), "{what}");
            assert_eq!(vm.take_voided(), None, "{what}");
            assert!(vm.review_enabled(), "{what}");
        }
        // Off the screen, or locked.
        let mut vm = filled();
        let press = vm.review_requested().expect("pressed");
        vm.off_screen();
        assert!(!vm.is_press(press));
        assert!(vm.review_name_status(press, NameStatus::Free).is_none());
        assert_eq!(vm.name_note(), "", "a stale answer says nothing");
    }

    #[test]
    fn an_edit_clears_the_refusal() {
        let mut vm = filled();
        vm.refusal = "Not enough RTM. You need 100 RTM for the fee.".to_owned();
        vm.amount_edited("5");
        assert_eq!(vm.view().refusal, "");
    }

    /// The three states of the name (spec 4), and that only "taken" turns
    /// Review off.
    #[test]
    fn the_name_states() {
        let mut vm = filled();
        let press = vm.review_requested().expect("pressed");
        assert!(vm.review_name_status(press, NameStatus::Unknown).is_some());
        assert_eq!(vm.name_note(), m::ASSET_NAME_UNKNOWN);
        assert_eq!(vm.name_error(), None);
        vm.press = None;
        assert!(vm.review_enabled(), "Unknown keeps Review on");

        let press = vm.review_requested().expect("pressed");
        assert!(vm.review_name_status(press, NameStatus::Free).is_some());
        assert_eq!(vm.name_note(), m::ASSET_NAME_FREE);
        vm.press = None;

        let press = vm.review_requested().expect("pressed");
        assert!(vm.review_name_status(press, NameStatus::Taken).is_none());
        assert_eq!(vm.name_error(), Some(m::ASSET_NAME_TAKEN));
        assert!(!vm.in_flight());
        assert!(!vm.review_enabled(), "Taken turns it off");
        assert!(vm.name_edited("OTHER"), "the local list is asked again");
        assert_eq!(vm.name_error(), None);
        assert!(vm.review_enabled());

        // While typing only "taken" speaks, and only for the standing name.
        vm.local_name_status("OTHER", NameStatus::Unknown);
        assert_eq!((vm.name_note(), vm.name_error()), ("", None));
        vm.local_name_status("OTHE", NameStatus::Taken);
        assert_eq!(vm.name_error(), None, "a late answer for an older name");
        vm.local_name_status("OTHER", NameStatus::Taken);
        assert_eq!(vm.name_error(), Some(m::ASSET_NAME_TAKEN));

        // A name the network refused stays taken when it is typed again.
        vm.refused_as_taken("GONE");
        assert!(!vm.name_edited("GONE"));
        assert_eq!(vm.name_error(), Some(m::ASSET_NAME_TAKEN));
    }

    #[test]
    fn owner_rows_default_to_the_first_and_flag_imported() {
        let mut vm = AssetCreateVm::new();
        vm.set_choices(Ok(wallet()));
        assert_eq!(vm.owner_sel, Some(OwnerSel::Row(0)));
        assert!(vm.new_address_available());
        let v = vm.view();
        assert_eq!(v.imported_warning, "");
        vm.owner_picked(1);
        assert_eq!(vm.view().imported_warning, m::ASSET_IMPORTED_OWNER_WARNING);
        assert_eq!(
            vm.view().owner_rows,
            [
                "Your first address · R9NVxT…6fjaaZ",
                "Backup wallet · R9ToqQ…UrARpy",
                "R9Z7iM…oaTixz",
            ]
        );
    }

    #[test]
    fn imported_only_wallet_has_no_new_address() {
        let mut vm = AssetCreateVm::new();
        vm.set_choices(Ok(vec![choice(A1, Some("Your first address"), true)]));
        assert!(!vm.new_address_available());
        vm.new_address_pressed();
        assert_eq!(vm.owner_sel, Some(OwnerSel::Row(0)));
    }

    /// A wallet that cannot create (watch-only: Core refuses the rows) says
    /// why; another wallet's rows take that back.
    #[test]
    fn refused_rows_say_why() {
        const WATCH_ONLY: &str = "This is a watch-only wallet, so it can't create or mint assets.";
        let mut vm = filled();
        vm.target_picked(1);
        vm.set_choices(Err(CoreError::Other(WATCH_ONLY.to_owned())));
        assert_eq!(vm.view().refusal, WATCH_ONLY);
        assert!(!vm.review_enabled());
        vm.amount_edited("5");
        assert_eq!(vm.view().refusal, WATCH_ONLY, "an edit changes nothing");
        vm.set_choices(Ok(wallet()));
        assert_eq!(vm.view().refusal, "");
        assert!(vm.review_enabled());
    }

    /// Another wallet or network: nothing of the last one stays.
    #[test]
    fn another_wallet_starts_over() {
        for network in [false, true] {
            let mut vm = filled();
            vm.refused_as_taken("GONE");
            let press = vm.review_requested().expect("pressed");
            if network {
                vm.set_network(Chain::Regtest);
            } else {
                vm.forget_wallet();
            }
            assert!(!vm.is_press(press));
            let v = vm.view();
            assert_eq!(v.max_supply, "");
            assert!(v.owner_rows.is_empty() && v.target_rows.len() == 2);
            assert!(!v.review_enabled && v.clears > 0);
            assert!(vm.name.is_empty() && vm.refused_names.is_empty());
            assert_eq!(vm.build_request(), None);
        }
        // The same network again keeps the form.
        let mut vm = filled();
        vm.set_network(Chain::Mainnet);
        assert!(vm.review_enabled());
    }

    fn rejected(reason: &str) -> CoreError {
        CoreError::BroadcastRejected {
            reason: reason.to_owned(),
            fee: false,
        }
    }

    /// How a Confirm ended, for the form: only a result that says nothing
    /// was sent leaves the same create one press away.
    #[test]
    fn create_outcomes() {
        let of = |e: CoreError| CreateOutcome::of::<()>(&Err(e));
        assert_eq!(CreateOutcome::of(&Ok(())), CreateOutcome::Sent);
        assert_eq!(
            of(rejected(
                "The name GOLD already exists on the network. Nothing was spent. Pick another name and try again."
            )),
            CreateOutcome::Taken
        );
        for not_sent in [
            rejected(
                "The network's asset fee just changed. Nothing was spent. Try again in a minute.",
            ),
            rejected("bad-txns"),
            CoreError::Other(
                "The wallet could not confirm it holds the owner key. Nothing was sent.".to_owned(),
            ),
            CoreError::Other("The disk is full. Nothing was sent.".to_owned()),
            // P6-X101 (P6-AS9b-R F1): Core's refusals BEFORE signing — its
            // real texts, word for word (send.rs:2761/2768/2820/2842,
            // lock_state.rs:422): nothing was signed, so the fields stay.
            CoreError::Other("draft is stale: inputs changed".to_owned()),
            CoreError::Other("draft is stale: an input is held by another send".to_owned()),
            CoreError::Other(
                "no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)"
                    .to_owned(),
            ),
            CoreError::StillSyncing,
        ] {
            assert_eq!(of(not_sent), CreateOutcome::NotSent);
        }
        for unknown in [
            CoreError::Other(format!("Stored badly. {MAY_STILL_GO_THROUGH}.")),
            CoreError::Other("task 12 panicked".to_owned()),
            CoreError::Other(String::new()),
        ] {
            assert_eq!(of(unknown), CreateOutcome::Unknown);
        }
    }

    /// Every sentence Core has for a create is shown alone (no "Two network
    /// peers refused", no Priority offer); an unknown result says that it
    /// may still go through, never that it failed.
    #[test]
    fn create_words() {
        for s in [
            "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.",
            "The network has asset creation switched off right now. Try again later.",
            "The network's asset fee is 300 RTM, above this wallet's limit of 255 RTM. Nothing was sent.",
            "The asset fee changed while you were reviewing. Nothing was sent. Review again.",
            "Not enough RTM. You need 101 RTM for the fee.",
            "This is a watch-only wallet, so it can't create or mint assets.",
            "The wallet could not confirm it holds the owner key. Nothing was sent.",
        ] {
            assert_eq!(create_error_message(&CoreError::Other(s.to_owned())), s);
        }
        for s in [
            "The name GOLD already exists on the network. Nothing was spent. Pick another name and try again.",
            "The network's asset fee just changed. Nothing was spent. Try again in a minute.",
            "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.",
            "All mints of GOLD are already used. Nothing was spent.",
            "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.",
            "The network did not accept this. Nothing was spent. (bad-x)",
        ] {
            assert_eq!(create_error_message(&rejected(s)), s);
        }
        assert_eq!(
            create_error_message(&rejected("bad-x")),
            "The network did not accept this. Nothing was spent. (bad-x)"
        );
        let unknown = format!("{MAY_STILL_GO_THROUGH}.");
        for e in ["task 12 panicked", ""] {
            assert_eq!(
                create_error_message(&CoreError::Other(e.to_owned())),
                unknown
            );
        }
        let own = format!("Stored badly. {MAY_STILL_GO_THROUGH}.");
        assert_eq!(create_error_message(&CoreError::Other(own.clone())), own);
        assert_eq!(create_error_message(&CoreError::StillSyncing), NOT_SYNCED);
        // P6-X101 (P6-AS9b-R F1): the pre-signing refusals read "nothing
        // was sent" — the stale draft in its own words, a missing
        // broadcaster on the send's line.
        for stale in [
            "draft is stale: inputs changed",
            "draft is stale: an input is held by another send",
        ] {
            assert_eq!(
                create_error_message(&CoreError::Other(stale.to_owned())),
                m::ASSET_CREATE_STALE
            );
        }
        assert_eq!(
            create_error_message(&CoreError::Other(
                "no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)"
                    .to_owned()
            )),
            "Send failed: no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)"
        );
    }

    fn draft() -> AssetCreateDraft {
        AssetCreateDraft {
            draft: Draft {
                id: DraftId(3),
                inputs: Vec::new(),
                outputs: Vec::new(),
                miner_fee_sats: 1_234,
                special_fee_sats: Some(10_000_000_000),
                size_bytes: 400,
                warnings: Vec::new(),
                change_index: None,
                asset_change_index: None,
            },
            name: "RLTEST.5".to_owned(),
            decimals: 2,
            amount_per_mint: 21_000_000_000,
            max_mints: 65_535,
            updatable: false,
            reference_hash: String::new(),
            owner: addr(A1),
            owner_label: Some("Your first address".to_owned()),
            owner_imported: false,
            target: addr(A1),
            target_in_wallet: true,
            fee_rtm: 1_000,
        }
    }

    fn rows_of(d: &AssetCreateDraft) -> Vec<(String, String)> {
        create_sheet("create 1", d, &wallet(), &Params::MAINNET).rows
    }

    fn row<'a>(rows: &'a [(String, String)], label: &str) -> Option<&'a str> {
        rows.iter()
            .find(|(l, _)| l == label)
            .map(|(_, v)| v.as_str())
    }

    /// The sheet's rows, in the spec's order, from Core's draft alone.
    #[test]
    fn the_create_sheet_rows() {
        let s = create_sheet("create 1", &draft(), &wallet(), &Params::MAINNET);
        assert_eq!(s.title, "Create RLTEST.5");
        assert_eq!(s.confirm, "Create asset");
        assert_eq!(
            s.note,
            "The creation fee is not refundable. The name and decimals can never be changed."
        );
        assert_eq!(s.asset_id, "create 1");
        let want = [
            ("Name", "RLTEST.5"),
            ("Decimals", "2"),
            ("Amount per mint", "21,000,000,000"),
            ("Number of mints", "65,535"),
            (
                "Maximum supply",
                "21,000,000,000 × 65,535 mints = 1,376,235,000,000,000 RLTEST.5",
            ),
            ("Changes later", "Not allowed"),
            ("Owner", "Your first address · R9NVxT…6fjaaZ"),
            ("Mint to", "Same as owner"),
            ("Creation fee", "1,000 RTM"),
            ("Network fee", "0.00001234 RTM"),
        ]
        .map(|(l, v)| (l.to_owned(), v.to_owned()));
        assert_eq!(s.rows, want);
        // The choices that move a row.
        let d = AssetCreateDraft {
            updatable: true,
            reference_hash: "ipfs://x".to_owned(),
            owner: addr(A3),
            owner_label: None,
            target: addr(A2),
            ..draft()
        };
        let rows = rows_of(&d);
        assert_eq!(row(&rows, "Changes later"), Some("Allowed"));
        assert_eq!(row(&rows, "IPFS hash"), Some("ipfs://x"));
        assert_eq!(row(&rows, "Owner"), Some("R9Z7iM…oaTixz"));
        assert_eq!(row(&rows, "Mint to"), Some("Backup wallet · R9ToqQ…UrARpy"));
        // Outside only when Core says so, whatever the picker's rows hold.
        let d = AssetCreateDraft {
            target: addr(OUT),
            target_in_wallet: false,
            ..draft()
        };
        assert_eq!(
            row(&rows_of(&d), "Mint to"),
            Some("R9eRbJ…8FG19V · outside this wallet")
        );
    }

    /// The explorer's calls end at once when the form stops them.
    #[test]
    fn a_stopped_explorer_call_ends_at_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("rt");
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        let never = std::future::pending::<u8>();
        let t = std::time::Instant::now();
        assert_eq!(rt.block_on(until_stopped(never, rx)), None);
        assert!(t.elapsed() < Duration::from_secs(5));
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(rt.block_on(until_stopped(async { 7 }, rx)), Some(7));
        drop(tx);
    }

    /// P6-X101 (P6-AS9b-R Q5): the form's production stop pair —
    /// `stoppable()` then the form's stop (what
    /// `AssetCreateDoor::stop_explorer` calls): every call still out ends,
    /// at once (its `until_stopped` race reads None, not the cap), and a
    /// call that ended on its own is pruned by the next `stoppable`.
    #[test]
    fn stopping_ends_every_call_that_is_still_out() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("rt");
        let stops = ExplorerStops::default();
        let a = stops.stoppable();
        let b = stops.stoppable();
        assert_eq!(
            stops
                .senders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            2,
            "both out"
        );
        // The form's stop: every call still out ends.
        stops.stop_all();
        rt.block_on(async {
            let never = std::future::pending::<u8>();
            let t0 = std::time::Instant::now();
            for rx in [a, b] {
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(2), until_stopped(never.clone(), rx))
                        .await,
                    Ok(None),
                    "the stop ends the call"
                );
            }
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "the stop ends it at once, not at the cap"
            );
        });
        // A call that ended on its own (its receiver dropped) is pruned by
        // the next stoppable, so the vec never grows.
        let c = stops.stoppable();
        drop(c);
        stops.stoppable();
        assert_eq!(
            stops
                .senders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            1,
            "the ended one is pruned; only the new call is out"
        );
    }

    /// P6-X101 (P6-AS9b-R Q5): a call that neither finishes nor stops gives
    /// up at its cap — the 3 s the form waits for the explorer. The real
    /// clock (tokio's `pause` is unstable and off here), bounded by an
    /// outer timeout: a regression (the cap gone) is a failed assert, not a
    /// hang.
    #[test]
    fn until_stopped_gives_up_at_the_cap() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("rt");
        rt.block_on(async {
            let never = std::future::pending::<u8>();
            // The stop side stays alive: the cap, not a stop, must end it.
            let (_tx, stop) = tokio::sync::oneshot::channel();
            let t0 = std::time::Instant::now();
            let res = tokio::time::timeout(
                EXPLORER_MAX + Duration::from_secs(7),
                until_stopped(never, stop),
            )
            .await;
            let res = match res {
                Ok(res) => res,
                Err(_) => panic!("until_stopped did not end at the cap"),
            };
            let elapsed = t0.elapsed();
            assert_eq!(res, None, "the cap ends it, not the work");
            assert!(elapsed >= EXPLORER_MAX, "ended early: {elapsed:?}");
            assert!(
                elapsed < EXPLORER_MAX + Duration::from_secs(5),
                "ended late: {elapsed:?}"
            );
        });
    }
}
