//! Tools screen (P6-V26 — consolidation spec §4 V26 row; finding 039 "The
//! page" and "The destination"; finding 026 part b): the Input consolidation
//! card.
//!
//! - **Planning.** Every input (the threshold, the destination, the fee)
//!   schedules one `Core::plan_consolidation` [`PLAN_DEBOUNCE_TICKS`]
//!   auto-lock ticks later (200 ms each, so typing never plans per keystroke),
//!   one in flight at a time; a result for an older request is dropped. The
//!   summary line is built from the plan's own numbers only (no GUI math).
//!   While the review sheet is open, or a run is on, nothing re-plans.
//! - **Confirm.** Once for the whole run (it is signed at confirm). A run is
//!   ONE round (P6-X44): round 1 of the plan.
//!   P6-V47: the sheet asks for exactly what the Send review sheet asks for
//!   (P6-V19b — [`SheetAuth`], from Core's lock status through the app VM's
//!   spending-window state, never a flag of the GUI's own): the window open
//!   (or "Ask again before sending" off) — no box, the row "Unlocked m:ss ·
//!   Lock now"; the window shut — the code box (two-step unlock on) or the
//!   password box (off). Every mode goes through the same Core path:
//!   `Core::open_spending_window` with the code or the password (so a
//!   success opens the 5-minute window), then
//!   `Core::confirm_consolidation_unlocked` — the legacy
//!   `confirm_consolidation(plan, password)` is no longer called. A wrong
//!   password or code, a code wait, a wrong clock or a closed window keeps
//!   the sheet and the plan with the Send sheet's own words
//!   ([`send::confirm_error_message`]); any other refusal (a stale coin, a
//!   changed destination, an expired plan) closes the sheet, says so in
//!   plain words and re-plans. Confirm's refusal is the guard: no per-plan
//!   address proof (V24a's open item, decided).
//! - **Progress.** `Core::consolidation_status` every [`POLL_TICKS`] ticks
//!   until the run ends: "Sending 3 of 5…", each txid, the runner's last
//!   reason (one line, capped), the one-peer warnings folded into one line
//!   with a count. This run's transactions only: no block is waited for and
//!   there is no countdown (P6-X44). When the plan had more rounds or
//!   (P6-X47b) counted inputs not confirmed yet, and the run sent anything,
//!   [`RUN_AGAIN_WARNING`] shows at its end (held behind the lock screen
//!   until the unlock).
//! - **Lock and close.** A lock closes the review sheet and wipes its
//!   password and code boxes; the progress view stays (the run was signed
//!   at confirm).
//!   Closing the window while a transaction is still `Queued` asks first.
//!
//! Error texts follow P6-V29a's plain-words pattern (sentence case, no
//! trailing period on a one-line message, the raw error only in the log).
//! They live here until V29a's `messages.rs` lands (expect a merge).

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::Txid;
use rl_core::api::{
    ConsolidationEnd, ConsolidationPlan, ConsolidationStatus, ConsolidationTxState, CoreError,
    CoreWarning, Draft, DustCoin, PlanId, ReceiveAddress, RunId, SecretString, SpendProof,
    TxStatus,
};
use rl_core::broadcast::ONE_PEER_WARNING;
use rl_core::{Address, Chain};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel};

use super::format::{amount_string, group_digits};
use super::router::Screen;
use super::send::{self, FeePreset, parse_rtm_to_sats, rtm_display};
use super::spend_window::SheetAuth;
use super::tx_detail::{params_for, short_id};
use super::{AppVm, VmResult, flatten_result, with_vm};
use crate::core_handle::CoreHandle;
use crate::{
    App, SendForm, Tools as ToolsGlobal, ToolsDust as ToolsDustGlobal, ToolsDustRow, ToolsTxRow,
};

/// The threshold box's default (039: "Combine inputs smaller than 200 RTM").
pub const DEFAULT_THRESHOLD: &str = "200";
/// Auto-lock ticks (200 ms each) between the last input and the plan.
pub const PLAN_DEBOUNCE_TICKS: u32 = 2;
/// Auto-lock ticks between two status polls of a running consolidation.
pub const POLL_TICKS: u32 = 5;
/// P6-X61: auto-lock ticks (5 s) before the page plans again after Core
/// refused because the wallet is still syncing.
pub const SYNC_RETRY_TICKS: u32 = 25;
/// P6-X61 (Michael 11-27): the notice while Core refuses to plan because the
/// wallet's scan has not settled ([`CoreError::StillSyncing`]); the page
/// plans again every [`SYNC_RETRY_TICKS`] until it has.
pub const STILL_SYNCING: &str =
    "The wallet is still syncing. Consolidation can start once it is synced";
/// The runner's last reason is shown capped to this many characters.
pub const REASON_CAP: usize = 120;
/// The destination list reads this many receiving addresses (V11's page).
pub const ADDRESS_PAGE: u32 = 100;
/// The destination box's default (039 "The destination").
pub const FIRST_ADDRESS: &str = "Your first address";
/// The secondary button's label and the box's prefix once it is used.
pub const UNUSED_ADDRESS: &str = "Unused address";
/// The threshold box's error line (Core's own wording, as one line).
pub const THRESHOLD_ERROR: &str = "Enter an amount above zero";
/// The custom fee field's error line (the Send form's).
pub const CUSTOM_ERROR: &str = "Fee must be 1–1000 sat/vB";

/// A door callback: the Core result, delivered on the command thread.
pub type ToolsDone<T> = Box<dyn FnOnce(Result<T, CoreError>) + Send + 'static>;

/// P6-V47: what the review sheet's "Confirm and send" hands Core — the box
/// the sheet showed ([`SheetAuth`]), read at the press.
pub enum ConsolidationProof {
    /// The row: the window is open (or "Ask again before sending" is off).
    Unlocked,
    /// The code box: two-step unlock on and the window shut.
    Code(SecretString),
    /// The password box: two-step unlock off and the window shut (or no
    /// lock status read yet).
    Password(SecretString),
}

impl ConsolidationProof {
    /// A box mode with an empty box (the row needs nothing).
    #[must_use]
    pub fn is_blank(&self) -> bool {
        match self {
            Self::Unlocked => false,
            Self::Code(s) | Self::Password(s) => s.is_empty(),
        }
    }
}

impl std::fmt::Debug for ConsolidationProof {
    /// Names the kind only — never the password or the code (rule 8).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unlocked => "Unlocked",
            Self::Code(_) => "Code",
            Self::Password(_) => "Password",
        })
    }
}

/// The Core calls the Tools card makes (the Send review's door pattern): the
/// production door goes through [`CoreHandle`]; tests hand in a fake.
pub trait ToolsDoor: Send + Sync {
    /// `Core::plan_consolidation` (or, with `include_dust` on, P6-X81's
    /// `Core::plan_consolidation_including_dust`: frozen dust joins round 1).
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
        include_dust: bool,
        done: ToolsDone<ConsolidationPlan>,
    );
    /// Confirm the plan (signs this run's transactions — round 1, P6-X44 —
    /// then the runner starts) — P6-V47:
    /// the Send sheet's path for every proof. The code or the password goes
    /// to `Core::open_spending_window` first (a success opens the 5-minute
    /// window; a refusal comes back as is and nothing is signed), then
    /// `Core::confirm_consolidation_unlocked`, in one command; the row
    /// (`Unlocked`) goes straight to `confirm_consolidation_unlocked`.
    fn confirm(&self, plan: PlanId, proof: ConsolidationProof, done: ToolsDone<RunId>);
    /// `Core::consolidation_status`.
    fn status(&self, done: Box<dyn FnOnce(Option<ConsolidationStatus>) + Send + 'static>);
    /// `Core::stop_consolidation`.
    fn stop(&self, done: ToolsDone<()>);
    /// One `Core::receive_addresses` page (the destination list).
    fn addresses(&self, done: ToolsDone<Vec<ReceiveAddress>>);
    /// `Core::current_receive_address` (the "Unused address" button: the
    /// address Receive shows, the same one until it is paid).
    fn unused_address(&self, done: ToolsDone<Address>);
    /// A clock in unix seconds. P6-X44: nothing reads it any more (a run is
    /// one round and waits for no block, so the countdown is gone); it stays
    /// so the door's shape does not change.
    fn now_unix(&self) -> i64 {
        unix_now()
    }

    // P6-X81: the Dust list (frozen dust, unconfirmed rows included so the
    // user can unfreeze them without waiting).
    /// `Core::list_dust`.
    fn list_dust(&self, done: ToolsDone<Vec<DustCoin>>);
    /// `Core::unfreeze_coin` (one row of the Dust list).
    fn unfreeze(&self, txid: Txid, vout: u32, done: ToolsDone<()>);
    /// `Core::sweep_dust`: that one coin by itself to an unused own
    /// receiving address — a DRAFT through the normal send review (nothing
    /// is broadcast; the fee shows on the sheet). Never mixed with other
    /// coins.
    fn sweep(&self, txid: Txid, vout: u32, done: ToolsDone<Draft>);
}

/// The wall clock in unix seconds (0 before 1970).
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The production door: every call runs on the Core command thread.
pub struct CoreToolsDoor {
    handle: CoreHandle,
}

impl CoreToolsDoor {
    /// A door over the app's Core handle.
    #[must_use]
    pub fn new(handle: CoreHandle) -> Self {
        Self { handle }
    }
}

impl ToolsDoor for CoreToolsDoor {
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
        include_dust: bool,
        done: ToolsDone<ConsolidationPlan>,
    ) {
        self.handle.call(
            move |core, rt| {
                if include_dust {
                    // P6-X81: the Dust list's "include dust" toggle — the
                    // frozen dust joins round 1 (off: the plain plan).
                    rt.block_on(core.plan_consolidation_including_dust(
                        threshold_sats,
                        destination,
                        fee_rate,
                    ))
                } else {
                    rt.block_on(core.plan_consolidation(threshold_sats, destination, fee_rate))
                }
            },
            move |res| done(flatten_result(res)),
        );
    }

    fn confirm(&self, plan: PlanId, proof: ConsolidationProof, done: ToolsDone<RunId>) {
        self.handle.call(
            move |core, rt| {
                rt.block_on(async {
                    let spend = match proof {
                        ConsolidationProof::Unlocked => None,
                        ConsolidationProof::Code(code) => Some(SpendProof::Code(code)),
                        ConsolidationProof::Password(pw) => Some(SpendProof::Password(pw)),
                    };
                    if let Some(spend) = spend {
                        core.open_spending_window(spend).await?;
                    }
                    core.confirm_consolidation_unlocked(plan).await
                })
            },
            move |res| done(flatten_result(res)),
        );
    }

    fn status(&self, done: Box<dyn FnOnce(Option<ConsolidationStatus>) + Send + 'static>) {
        self.handle.call(
            |core, rt| rt.block_on(core.consolidation_status()),
            move |res| done(res.ok().flatten()),
        );
    }

    fn stop(&self, done: ToolsDone<()>) {
        self.handle.call(
            |core, rt| rt.block_on(core.stop_consolidation()),
            move |res| done(flatten_result(res)),
        );
    }

    fn addresses(&self, done: ToolsDone<Vec<ReceiveAddress>>) {
        self.handle.call(
            |core, rt| rt.block_on(core.receive_addresses(0, ADDRESS_PAGE)),
            move |res| done(flatten_result(res)),
        );
    }

    fn unused_address(&self, done: ToolsDone<Address>) {
        self.handle.call(
            |core, rt| rt.block_on(core.current_receive_address()),
            move |res| done(flatten_result(res)),
        );
    }

    // P6-X81: the Dust list.
    fn list_dust(&self, done: ToolsDone<Vec<DustCoin>>) {
        self.handle.call(
            |core, rt| rt.block_on(core.list_dust()),
            move |res| done(flatten_result(res)),
        );
    }

    fn unfreeze(&self, txid: Txid, vout: u32, done: ToolsDone<()>) {
        self.handle.call(
            move |core, rt| rt.block_on(core.unfreeze_coin(txid, vout)),
            move |res| done(flatten_result(res)),
        );
    }

    fn sweep(&self, txid: Txid, vout: u32, done: ToolsDone<Draft>) {
        self.handle.call(
            // to_internal: the coin moves to an unused own receiving address
            // (never mixed with other coins — one input, one payment).
            move |core, rt| rt.block_on(core.sweep_dust(txid, vout, true)),
            move |res| done(flatten_result(res)),
        );
    }
}

/// A door result, back on the Slint thread through the app VM's channel.
#[derive(Debug)]
pub enum ToolsResult {
    /// A plan landed for request `seq`.
    Plan {
        seq: u64,
        res: Result<ConsolidationPlan, CoreError>,
    },
    /// The confirm's answer.
    Confirm(Result<RunId, CoreError>),
    /// A status poll's answer (`None`: no run in Core any more).
    Status(Option<ConsolidationStatus>),
    /// Stop's answer.
    Stop(Result<(), CoreError>),
    /// The destination list's page.
    Addresses(Result<Vec<ReceiveAddress>, CoreError>),
    /// The unused address.
    Unused(Result<Address, CoreError>),
    /// P6-X81: the Dust list (frozen dust).
    DustList(Result<Vec<DustCoin>, CoreError>),
    /// P6-X81: one row's Unfreeze.
    Unfreeze {
        op: (Txid, u32),
        res: Result<(), CoreError>,
    },
    /// P6-X81: one row's Sweep alone (a draft through the send review).
    Sweep(Result<Draft, CoreError>),
}

/// Where the combined inputs go (039 "The destination").
#[derive(Clone, Debug, PartialEq, Eq)]
enum Destination {
    /// Core's default: the wallet's first receiving address.
    First,
    /// A used or labelled own receiving address, picked from the list.
    Own {
        address: Address,
        label: Option<String>,
    },
    /// The address Receive shows ("Unused address").
    Unused(Address),
}

impl Destination {
    fn address(&self) -> Option<Address> {
        match self {
            Self::First => None,
            Self::Own { address, .. } | Self::Unused(address) => Some(address.clone()),
        }
    }
}

/// One plan request leaving through the door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanRequest {
    /// The request's sequence number (a result for an older one is dropped).
    pub seq: u64,
    pub threshold_sats: u64,
    pub destination: Option<Address>,
    pub fee_rate: Option<u32>,
    /// P6-X81: the Dust list's "include dust" toggle (off by default): the
    /// frozen dust joins round 1.
    pub include_dust: bool,
}

/// A running (or just ended) consolidation.
#[derive(Debug)]
struct RunState {
    /// The last polled status (`None` until the first poll lands).
    status: Option<ConsolidationStatus>,
    /// The plan's transaction count (the title before the first poll).
    planned_txs: u32,
    poll_due: u32,
    poll_in_flight: bool,
    stop_requested: bool,
    /// Core had no run any more (a Core restart): the view stops polling.
    lost: bool,
    /// One-peer warnings seen during the run (shown once, with a count).
    one_peer: u32,
    /// [`RUN_AGAIN_WARNING`] shows once the run has ended having sent
    /// anything (C4): the plan's [`ConsolidationPlan::run_again_after`] —
    /// P6-X44, more than one round; P6-X47b, a one-round plan whose inputs
    /// not confirmed yet need another run; P6-X61 C1, only when those coins
    /// worth moving plus this run's outputs under the threshold are two or
    /// more.
    run_again: bool,
    /// P6-X61 C2: the plan's inputs past round 1's cap
    /// (`left_for_next_run`): the end says they are left for the next run.
    left: u32,
}

impl RunState {
    fn ended(&self) -> bool {
        self.lost
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.progress.end.is_some())
    }
}

/// The Tools card's state (the pure part — every Core call goes through the
/// app VM, see the `impl AppVm` block below).
#[derive(Debug)]
pub struct ToolsVm {
    network: Chain,
    threshold_text: String,
    threshold_error: String,
    destination: Destination,
    /// The destination list: own receiving addresses that are used or
    /// labelled (039: "only used or labelled own receiving addresses").
    dest_rows: Vec<(Address, Option<String>)>,
    /// The address "Your first address" stands for (P6-X35): the one Core's
    /// plan paid while it was chosen (receive index 0, or a WIF-only
    /// wallet's imported address); `None` until such a plan lands.
    first_address: Option<Address>,
    dest_open: bool,
    preset: FeePreset,
    custom_rate: Option<u32>,
    custom_error: String,
    plan_due: Option<u32>,
    plan_seq: u64,
    plan_in_flight: bool,
    plan: Option<ConsolidationPlan>,
    /// A plan error in plain words ("" = none).
    notice: String,
    /// A confirm refusal in plain words, until the next input ("" = none).
    refusal: String,
    review_open: bool,
    confirming: bool,
    confirm_error: String,
    /// The password and code boxes must be wiped on the next sync.
    wipe_boxes: bool,
    /// P6-V47: what Confirm needs (the row, the code box or the password
    /// box) — set by the app VM from Core's lock status only, like the Send
    /// sheet's ([`super::send::ReviewVm::set_auth`]).
    auth: SheetAuth,
    /// Core's two-step flag (a window refusal brings the right box back).
    second_factor: bool,
    /// The row's text ("Unlocked 3:10") while the row shows.
    unlocked_text: String,
    run: Option<RunState>,
    /// P6-X44 C5: what the run of the plan being confirmed will be — round
    /// 1's transaction count, whether the "run again" notice applies
    /// ([`ConsolidationPlan::run_again_after`]) and (P6-X61 C2) its inputs
    /// left for the next run — taken at "Confirm and send", so a lock that
    /// drops `plan` while the confirm is in flight cannot lose them.
    confirm_shape: (u32, bool, u32),
    /// P6-X44: the "run again" notice is due (until OK or Escape).
    run_notice: bool,
    /// P6-X44 C2: the wallet is locked, so a due notice waits behind the
    /// lock screen (it neither shows nor takes the focus there) and shows
    /// after the unlock.
    notice_held: bool,
    close_warning: bool,
    close_confirmed: bool,
    /// P6-X81: the Dust list's "Include dust in consolidation" toggle (off
    /// by default): when on, a plan takes the frozen dust into round 1.
    include_dust: bool,
    /// P6-X81: the frozen dust (`Core::list_dust`, on entering the page and
    /// after an Unfreeze / Sweep).
    dust: Vec<DustCoin>,
    // What the last sync pushed into the global's models (a model is
    // rebuilt only when its rows change).
    pushed_dest: Vec<String>,
    pushed_tx: Vec<(String, String, String)>,
    pushed_rounds: Vec<String>,
    /// P6-X81: the Dust rows last pushed.
    pushed_dust: Vec<(String, String, String)>,
}

impl Default for ToolsVm {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolsVm {
    /// The card as it opens: 200 RTM, "Your first address", the Minimum
    /// fee (P6-V06: the Send form's and the CLI's default, 1 sat/vB).
    #[must_use]
    pub fn new() -> Self {
        Self {
            network: Chain::Mainnet,
            threshold_text: DEFAULT_THRESHOLD.to_owned(),
            threshold_error: String::new(),
            destination: Destination::First,
            dest_rows: Vec::new(),
            first_address: None,
            dest_open: false,
            preset: FeePreset::default(),
            custom_rate: None,
            custom_error: String::new(),
            plan_due: None,
            plan_seq: 0,
            plan_in_flight: false,
            plan: None,
            notice: String::new(),
            refusal: String::new(),
            review_open: false,
            confirming: false,
            confirm_error: String::new(),
            wipe_boxes: false,
            auth: SheetAuth::Password,
            second_factor: false,
            unlocked_text: String::new(),
            run: None,
            confirm_shape: (0, false, 0),
            run_notice: false,
            notice_held: false,
            close_warning: false,
            close_confirmed: false,
            include_dust: false,
            dust: Vec::new(),
            pushed_dest: Vec::new(),
            pushed_tx: Vec::new(),
            pushed_rounds: Vec::new(),
            pushed_dust: Vec::new(),
        }
    }

    /// The address display form follows the wallet chain.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
    }

    fn show_address(&self, a: &Address) -> String {
        a.display(params_for(self.network))
    }

    // ---- inputs -----------------------------------------------------------

    /// The threshold box changed: validate (> 0 RTM) and re-plan shortly.
    pub fn threshold_edited(&mut self, text: &str) {
        self.threshold_text = text.to_owned();
        self.threshold_error = if self.threshold_sats().is_some() {
            String::new()
        } else {
            THRESHOLD_ERROR.to_owned()
        };
        self.input_changed();
    }

    /// The threshold in sats (`None`: empty, not a number, or zero).
    #[must_use]
    pub fn threshold_sats(&self) -> Option<u64> {
        parse_rtm_to_sats(self.threshold_text.trim())
            .ok()
            .filter(|s| *s > 0)
    }

    /// A fee chip was picked (0 minimum · 1 priority · 2 custom — the Send
    /// form's chips since P6-V06; out of range = ignored).
    pub fn preset_changed(&mut self, index: i32) {
        self.preset = match index {
            0 => FeePreset::Minimum,
            1 => FeePreset::Priority,
            2 => FeePreset::Custom,
            _ => return,
        };
        if self.preset != FeePreset::Custom {
            self.custom_error.clear();
        }
        self.input_changed();
    }

    /// The custom fee field changed (1..=1000 sat/vB).
    pub fn custom_rate_edited(&mut self, text: &str) {
        match text.trim().parse::<u32>() {
            Ok(n) if (1..=1000).contains(&n) => {
                self.custom_rate = Some(n);
                self.custom_error.clear();
            }
            _ => {
                self.custom_rate = None;
                self.custom_error = CUSTOM_ERROR.to_owned();
            }
        }
        self.input_changed();
    }

    /// The fee rate the plan asks for: `Some(None)` = the wallet default
    /// (Minimum, as on Send — Core's default is 1 sat/vB since P6-V06);
    /// `None` = a custom rate that is not valid yet.
    fn fee_rate(&self) -> Option<Option<u32>> {
        match self.preset {
            FeePreset::Minimum => Some(None),
            FeePreset::Custom => self.custom_rate.map(Some),
            p => Some(p.rate()),
        }
    }

    /// The destination box was pressed: the list opens or closes. Returns
    /// `true` when it opened (the caller refreshes the rows).
    pub fn destination_toggled(&mut self) -> bool {
        self.dest_open = !self.dest_open;
        self.dest_open
    }

    /// A destination row was picked (row 0 = "Your first address").
    pub fn destination_picked(&mut self, row: i32) {
        self.dest_open = false;
        let pick = match usize::try_from(row) {
            Ok(0) => Some(Destination::First),
            Ok(i) => self.dest_rows.get(i - 1).map(|(a, l)| Destination::Own {
                address: a.clone(),
                label: l.clone(),
            }),
            Err(_) => None,
        };
        if let Some(d) = pick
            && d != self.destination
        {
            self.destination = d;
            self.input_changed();
        }
    }

    /// The destination list's page landed: keep the used or labelled rows.
    /// A failure keeps the earlier rows (the app VM toasts a changed wallet
    /// file, P6-X17).
    pub fn apply_addresses(&mut self, res: Result<Vec<ReceiveAddress>, CoreError>) {
        match res {
            Ok(rows) => {
                self.dest_rows = rows
                    .into_iter()
                    .filter(|r| r.used || r.label.is_some())
                    .map(|r| (r.address, r.label))
                    .collect();
            }
            Err(e) => tracing::warn!("tools: receive_addresses failed: {e}"),
        }
    }

    /// "Unused address" landed: the box shows it and the plan pays it. A
    /// changed wallet file leaves the line alone (the app VM toasts it,
    /// P6-X17 round 2: "Try again" would not help).
    pub fn apply_unused(&mut self, res: Result<Address, CoreError>) {
        match res {
            Ok(a) => {
                self.dest_open = false;
                let d = Destination::Unused(a);
                if d != self.destination {
                    self.destination = d;
                    self.input_changed();
                }
            }
            Err(CoreError::WalletFileChanged) => {
                tracing::warn!("tools: current_receive_address failed: the wallet file changed");
            }
            Err(e) => {
                tracing::warn!("tools: current_receive_address failed: {e}");
                self.notice = "Couldn't get an unused address. Try again".to_owned();
            }
        }
    }

    fn input_changed(&mut self) {
        self.refusal.clear();
        self.schedule();
    }

    // ---- planning ---------------------------------------------------------

    /// A re-plan after the debounce (never while the review sheet is open
    /// or a run is on).
    pub fn schedule(&mut self) {
        if self.frozen() {
            return;
        }
        self.plan_due = Some(PLAN_DEBOUNCE_TICKS);
    }

    /// A re-plan on the next tick (entering the page, after a refusal).
    pub fn schedule_now(&mut self) {
        if self.frozen() {
            return;
        }
        self.plan_due = Some(0);
    }

    /// Live re-planning stops while the review sheet is open, and while a
    /// run is on (or its end is still shown).
    fn frozen(&self) -> bool {
        self.review_open || self.run.is_some()
    }

    /// One tick on the Tools page: the plan request that is due now, if any.
    pub fn plan_tick(&mut self) -> Option<PlanRequest> {
        if self.frozen() {
            return None;
        }
        let due = self.plan_due?;
        if due > 0 {
            self.plan_due = Some(due - 1);
            return None;
        }
        if self.plan_in_flight {
            return None; // fires when the one in flight lands
        }
        self.plan_due = None;
        let (Some(threshold_sats), Some(fee_rate)) = (self.threshold_sats(), self.fee_rate())
        else {
            self.plan = None;
            return None;
        };
        self.plan_seq += 1;
        self.plan_in_flight = true;
        Some(PlanRequest {
            seq: self.plan_seq,
            threshold_sats,
            destination: self.destination.address(),
            fee_rate,
            include_dust: self.include_dust,
        })
    }

    /// No door (a node-less app): the request goes nowhere.
    fn plan_unavailable(&mut self, seq: u64) {
        if seq == self.plan_seq {
            self.plan_in_flight = false;
        }
    }

    /// A plan landed. A result for an older request, or one that lands
    /// after the inputs moved (or the sheet opened), is dropped.
    pub fn apply_plan(&mut self, seq: u64, res: Result<ConsolidationPlan, CoreError>) {
        if seq != self.plan_seq {
            return;
        }
        self.plan_in_flight = false;
        if self.plan_due.is_some() || self.frozen() {
            return;
        }
        match res {
            Ok(p) => {
                // A plan landing now was asked for the current destination
                // (an input since re-arms the debounce and drops it above).
                if self.destination == Destination::First {
                    self.first_address = Some(p.destination.clone());
                }
                self.plan = Some(p);
                self.notice.clear();
            }
            Err(e) => {
                tracing::warn!("tools: plan_consolidation failed: {e}");
                self.plan = None;
                self.notice = plan_error_text(&e);
                // P6-X61: Core plans once the scan has settled; nothing
                // else re-plans then (the balances may not change), so the
                // page asks again in a while.
                if e == CoreError::StillSyncing {
                    self.plan_due = Some(SYNC_RETRY_TICKS);
                }
            }
        }
    }

    /// The current plan (tests and the review sheet).
    #[must_use]
    pub fn plan(&self) -> Option<&ConsolidationPlan> {
        self.plan.as_ref()
    }

    /// "Input Consolidation" is enabled: a fresh, non-empty plan.
    #[must_use]
    pub fn can_start(&self) -> bool {
        self.plan_due.is_none()
            && !self.plan_in_flight
            && !self.frozen()
            && self
                .plan
                .as_ref()
                .is_some_and(|p| p.id.is_some() && p.empty.is_none())
    }

    // ---- review -----------------------------------------------------------

    /// "Input Consolidation" was pressed: the review sheet opens.
    pub fn open_review(&mut self) -> bool {
        if !self.can_start() {
            return false;
        }
        self.review_open = true;
        self.dest_open = false;
        self.confirm_error.clear();
        self.refusal.clear();
        true
    }

    /// The review sheet is open.
    #[must_use]
    pub fn review_open(&self) -> bool {
        self.review_open
    }

    /// Cancel (or Escape): the sheet closes, the password and code boxes
    /// wipe, and the card plans afresh.
    pub fn cancel_review(&mut self) {
        if !self.review_open || self.confirming {
            return;
        }
        self.review_open = false;
        self.confirm_error.clear();
        self.wipe_boxes = true;
        self.schedule_now();
    }

    /// A confirm is in flight (its mode stays until it lands).
    #[must_use]
    pub fn confirming(&self) -> bool {
        self.confirming
    }

    /// P6-V47: what Confirm needs now (the Send sheet's [`SheetAuth`]).
    #[must_use]
    pub fn auth(&self) -> SheetAuth {
        self.auth
    }

    /// P6-V47: the mode Core's lock status gives (through the app VM), with
    /// Core's two-step flag. A changed mode empties both boxes, so nothing
    /// typed for one shows in the other (the code box is not masked) — the
    /// Send sheet's rule. `true` = the mode changed.
    pub fn set_auth(&mut self, auth: SheetAuth, second_factor: bool) -> bool {
        self.second_factor = second_factor;
        if self.auth == auth {
            return false;
        }
        self.auth = auth;
        self.wipe_boxes = true;
        true
    }

    /// P6-V47: the row's text ("Unlocked 3:10"); `true` = it changed.
    pub fn set_unlocked_text(&mut self, text: String) -> bool {
        if self.unlocked_text == text {
            return false;
        }
        self.unlocked_text = text;
        true
    }

    /// P6-V47: Core refused the confirm for the window
    /// (`SpendingWindowClosed`) or wants the code (`SecondFactorRequired`):
    /// the box comes back at once — the code box with two-step unlock on —
    /// and the plan stays for the retry (the Send sheet's `window_shut`).
    fn window_shut(&mut self, code_required: bool) {
        if code_required {
            self.second_factor = true;
        }
        let auth = if self.second_factor {
            SheetAuth::Code
        } else {
            SheetAuth::Password
        };
        self.set_auth(auth, self.second_factor);
    }

    /// "Confirm and send": the plan to confirm (`None` while one is in
    /// flight or there is nothing to confirm).
    pub fn begin_confirm(&mut self) -> Option<PlanId> {
        if !self.review_open || self.confirming {
            return None;
        }
        let plan = self.plan.as_ref()?;
        let id = plan.id?;
        // P6-X44 C5: the run's shape now, while the plan is certainly here
        // (a lock clears `plan` while the confirm is in flight).
        self.confirm_shape = (
            plan.rounds.first().map_or(0, |r| r.txs),
            plan.run_again_after(),
            plan.left_for_next_run,
        );
        self.confirming = true;
        self.confirm_error.clear();
        Some(id)
    }

    /// The confirm's answer.
    pub fn apply_confirm(&mut self, res: Result<RunId, CoreError>) {
        self.confirming = false;
        match res {
            Ok(_run) => {
                // P6-X44: a run is round 1 of the plan; its shape was taken
                // at "Confirm and send" (C5).
                self.plan = None;
                let (planned_txs, run_again, left) = std::mem::take(&mut self.confirm_shape);
                self.review_open = false;
                self.confirm_error.clear();
                self.wipe_boxes = true;
                self.run = Some(RunState {
                    status: None,
                    planned_txs,
                    poll_due: 0,
                    poll_in_flight: false,
                    stop_requested: false,
                    lost: false,
                    one_peer: 0,
                    run_again,
                    left,
                });
            }
            // P6-V47: a refusal the user answers on the sheet itself — a
            // wrong password or code, a code wait, a wrong clock, the window
            // closed or a code wanted (the Send sheet's set,
            // `send::keeps_sheet_open`) — keeps the sheet and the plan (V24a:
            // Core keeps the plan), in the Send sheet's words (never the raw
            // error); the boxes are already empty. A window refusal brings
            // the right box back at once (the app VM re-reads the status).
            Err(e) if send::keeps_sheet_open(&e) => {
                match e {
                    CoreError::SpendingWindowClosed => self.window_shut(false),
                    CoreError::SecondFactorRequired => self.window_shut(true),
                    _ => {}
                }
                if self.review_open {
                    self.confirm_error = send::confirm_error_message(&e);
                }
                self.wipe_boxes = true;
            }
            Err(e) => {
                tracing::warn!("tools: confirm refused: {e}");
                self.review_open = false;
                self.confirm_error.clear();
                self.wipe_boxes = true;
                self.plan = None;
                self.refusal = confirm_refusal_text(&e);
                self.schedule_now();
            }
        }
    }

    // ---- lock -------------------------------------------------------------

    /// The wallet locked: the review sheet closes and its password and code
    /// boxes wipe; the progress view stays (every round was signed at
    /// confirm). Core may drop the plan on a lock, so the card plans afresh
    /// once the page shows again. Core closed the window: the next sheet
    /// takes its mode from a fresh status read.
    pub fn on_lock(&mut self) {
        self.review_open = false;
        self.confirm_error.clear();
        self.dest_open = false;
        self.wipe_boxes = true;
        self.auth = SheetAuth::Password;
        self.unlocked_text.clear();
        // P6-X44 C2: the "run again" notice never shows over the lock
        // screen (nor tells a passer-by that a consolidation ran).
        self.notice_held = true;
        if self.run.is_none() {
            self.plan = None;
            self.schedule_now();
        }
    }

    /// P6-X44 C2: the wallet unlocked: a notice that came while it was
    /// locked shows now.
    pub fn on_unlock(&mut self) {
        self.notice_held = false;
    }

    // ---- the run ----------------------------------------------------------

    /// A run is on (or its end is still shown).
    #[must_use]
    pub fn progress_shown(&self) -> bool {
        self.run.is_some()
    }

    /// One tick: a status poll is due now.
    pub fn poll_tick(&mut self) -> bool {
        let Some(run) = &mut self.run else {
            return false;
        };
        if run.ended() || run.poll_in_flight {
            return false;
        }
        if run.poll_due > 0 {
            run.poll_due -= 1;
            return false;
        }
        run.poll_in_flight = true;
        run.poll_due = POLL_TICKS;
        true
    }

    /// A status poll landed.
    pub fn apply_status(&mut self, st: Option<ConsolidationStatus>) {
        let Some(run) = &mut self.run else {
            return;
        };
        run.poll_in_flight = false;
        match st {
            Some(s) => {
                // P6-X44: the plan had more rounds and this run has ended
                // having sent something: say that another run is needed.
                // C4: whatever the end — a stopped or partly refused run
                // that sent transactions leaves outputs under the threshold
                // too; a run that sent nothing has nothing to wait for.
                // (Polling stops at the end, so this lands once.) P6-X47b
                // (Michael 11-26, P6-X44-d1 F4): a one-round run too, when the
                // plan counted inputs that are not confirmed yet — P6-X61
                // C1: two or more for a next run, with this run's outputs
                // under the threshold (`run_again_after`).
                if run.run_again && s.progress.end.is_some() && s.progress.sent > 0 {
                    self.run_notice = true;
                }
                run.status = Some(s);
            }
            None => run.lost = true,
        }
    }

    /// P6-X44: the "run again" notice is on screen: due, and not held by a
    /// lock (C2).
    #[must_use]
    pub fn run_notice_shown(&self) -> bool {
        self.run_notice && !self.notice_held
    }

    /// P6-X44: OK (or Escape) on the "run again" notice.
    pub fn run_notice_closed(&mut self) {
        self.run_notice = false;
    }

    /// Stop: the runner stops before the next transaction. Returns `true`
    /// when the stop must go to Core.
    pub fn stop_pressed(&mut self) -> bool {
        match &mut self.run {
            Some(run) if !run.ended() && !run.stop_requested => {
                run.stop_requested = true;
                true
            }
            _ => false,
        }
    }

    /// Stop's answer: the next poll shows the end.
    pub fn apply_stop(&mut self, res: Result<(), CoreError>) {
        if let Err(e) = res {
            tracing::warn!("tools: stop_consolidation failed: {e}");
        }
        if let Some(run) = &mut self.run {
            run.poll_due = 0;
        }
    }

    /// "Done" after the run ended: back to the form, which plans afresh.
    pub fn done_pressed(&mut self) {
        if self.run.as_ref().is_some_and(RunState::ended) {
            self.run = None;
            self.schedule_now();
        }
    }

    /// "Plan again at Priority" (spec §2.4: the run ended with fee_too_low).
    pub fn priority_pressed(&mut self) {
        if self.priority_offered() {
            self.run = None;
            self.preset = FeePreset::Priority;
            self.custom_error.clear();
            self.schedule_now();
        }
    }

    fn priority_offered(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|r| r.ended() && r.status.as_ref().is_some_and(|s| s.progress.fee_too_low))
    }

    /// A Core warning while a run is on: the runner's repeated one-peer
    /// warnings fold into one line with a count (`true` = folded, no toast).
    pub fn fold_warning(&mut self, w: &CoreWarning) -> bool {
        let Some(run) = &mut self.run else {
            return false;
        };
        if run.ended() {
            return false;
        }
        match w {
            CoreWarning::Message(m) if m == ONE_PEER_WARNING => {
                run.one_peer = run.one_peer.saturating_add(1);
                true
            }
            _ => false,
        }
    }

    /// The lowest round with a transaction still `Queued` (`None`: nothing
    /// is waiting to be sent). Right after confirm, before the first poll,
    /// every round is queued.
    #[must_use]
    pub fn queued_round(&self) -> Option<u32> {
        let run = self.run.as_ref()?;
        if run.ended() {
            return None;
        }
        match &run.status {
            None => Some(1),
            Some(s) => s
                .txs
                .iter()
                .filter(|t| t.state == ConsolidationTxState::Queued)
                .map(|t| t.round)
                .min(),
        }
    }

    // ---- close ------------------------------------------------------------

    /// The window is closing: `true` = keep it open and warn first (a
    /// transaction is still `Queued`, and the user has not said "Close
    /// anyway").
    pub fn close_requested(&mut self) -> bool {
        if self.close_confirmed {
            return false;
        }
        if self.queued_round().is_some() {
            self.close_warning = true;
            return true;
        }
        false
    }

    /// "Keep open".
    pub fn close_kept(&mut self) {
        self.close_warning = false;
    }

    /// "Close anyway": the next close request goes through.
    pub fn close_anyway(&mut self) {
        self.close_warning = false;
        self.close_confirmed = true;
    }

    // ---- texts ------------------------------------------------------------

    /// The destination box's two lines (P6-X35): what the address is ("Your
    /// first address", its label, "Unused address"; an unlabelled one shows
    /// itself) and the address shortened ("" while not known yet: the first
    /// address is the one Core's first plan pays).
    fn destination_lines(&self) -> (String, String) {
        match &self.destination {
            Destination::First => (
                FIRST_ADDRESS.to_owned(),
                self.first_short().unwrap_or_default(),
            ),
            Destination::Own { address, label } => {
                let short = short_address(&self.show_address(address));
                match label.as_deref() {
                    Some(l) if !l.is_empty() => (l.to_owned(), short),
                    _ => (short, String::new()),
                }
            }
            Destination::Unused(a) => (
                UNUSED_ADDRESS.to_owned(),
                short_address(&self.show_address(a)),
            ),
        }
    }

    /// The first address, shortened, once a plan named it.
    fn first_short(&self) -> Option<String> {
        self.first_address
            .as_ref()
            .map(|a| short_address(&self.show_address(a)))
    }

    fn destination_text(&self) -> String {
        let (what, short) = self.destination_lines();
        join_line(&what, &short)
    }

    fn destination_rows(&self) -> Vec<String> {
        let mut rows = vec![join_line(
            FIRST_ADDRESS,
            &self.first_short().unwrap_or_default(),
        )];
        rows.extend(
            self.dest_rows
                .iter()
                .map(|(a, l)| row_text(l.as_deref(), &self.show_address(a))),
        );
        rows
    }

    fn destination_sel(&self) -> i32 {
        match &self.destination {
            Destination::First => 0,
            Destination::Own { address, .. } => self
                .dest_rows
                .iter()
                .position(|(a, _)| a == address)
                .and_then(|i| i32::try_from(i + 1).ok())
                .unwrap_or(-1),
            Destination::Unused(_) => -1,
        }
    }

    // ---- P6-X81: the Dust list ----------------------------------------------

    /// The "Include dust in consolidation" toggle (off by default).
    #[must_use]
    pub fn include_dust(&self) -> bool {
        self.include_dust
    }

    /// The toggle flipped: re-plan at once (the frozen dust joins round 1,
    /// or leaves it).
    pub fn set_include_dust(&mut self, on: bool) {
        if on != self.include_dust {
            self.include_dust = on;
            self.schedule_now();
        }
    }

    /// A `Core::list_dust` result landed (on entering the page, after an
    /// Unfreeze / Sweep). On error the last rows stay (the app VM's toast
    /// carries the failure).
    pub fn apply_dust_list(&mut self, res: Result<Vec<DustCoin>, CoreError>) {
        if let Ok(coins) = res {
            self.dust = coins;
        }
    }

    /// One row's Unfreeze / Sweep alone: the row's outpoint (`None` for an
    /// index past the list — a press that missed its row).
    #[must_use]
    pub fn dust_row(&self, index: i32) -> Option<(Txid, u32)> {
        self.dust
            .get(usize::try_from(index).ok()?)
            .map(|c| (c.txid, c.vout))
    }

    /// The list's rows for the global's model: (address, amount, status).
    fn dust_rows(&self) -> Vec<(String, String, String)> {
        self.dust
            .iter()
            .map(|c| {
                (
                    c.address.as_str().to_owned(),
                    amount_string(c.amount_sat),
                    match c.status {
                        TxStatus::Unverified | TxStatus::Unconfirmed => "Unconfirmed".to_owned(),
                        TxStatus::Instant => "Instant".to_owned(),
                        TxStatus::Confirmed => "Confirmed".to_owned(),
                        TxStatus::Final => "Final".to_owned(),
                        TxStatus::Conflicted => "Conflicted".to_owned(),
                        TxStatus::Dropped => "Dropped".to_owned(),
                    },
                )
            })
            .collect()
    }

    /// The summary line (from the plan; "" while there is none).
    #[must_use]
    pub fn summary(&self) -> String {
        if self.threshold_sats().is_none() {
            return String::new();
        }
        self.plan.as_ref().map(summary_line).unwrap_or_default()
    }

    fn notice_text(&self) -> String {
        if self.refusal.is_empty() {
            self.notice.clone()
        } else {
            self.refusal.clone()
        }
    }

    /// The progress view's main line.
    #[must_use]
    pub fn progress_title(&self) -> String {
        let Some(run) = &self.run else {
            return String::new();
        };
        if run.lost {
            return "The run ended. Activity shows what was sent".to_owned();
        }
        let Some(s) = &run.status else {
            return if run.planned_txs > 0 {
                format!("Sending 1 of {}…", run.planned_txs)
            } else {
                "Sending…".to_owned()
            };
        };
        let p = &s.progress;
        if let Some(end) = p.end {
            let text = end_text(end, p.sent, p.total, p.coins_unchanged);
            // P6-X61 C2: inputs past the cap remain, in the summary's words.
            return if run.left > 0 {
                let sep = if text.ends_with('.') { " " } else { ". " };
                format!("{text}{sep}{}", left_note(run.left))
            } else {
                text
            };
        }
        if run.stop_requested {
            return "Stopping after this transaction…".to_owned();
        }
        let at = (p.sent + p.not_accepted + 1).min(p.total.max(1));
        format!("Sending {at} of {}…", p.total)
    }

    fn tx_rows(&self) -> Vec<(String, String, String)> {
        let Some(s) = self.run.as_ref().and_then(|r| r.status.as_ref()) else {
            return Vec::new();
        };
        s.txs
            .iter()
            .map(|t| {
                let word = state_word(t.state);
                let id = t.txid.to_string();
                // P6-X44: a run is one round, so the rows carry no round.
                (word.to_owned(), short_id(&id), format!("{word}, {id}"))
            })
            .collect()
    }

    fn reason_text(&self) -> String {
        self.run
            .as_ref()
            .and_then(|r| r.status.as_ref())
            .and_then(|s| s.last_reason.as_deref())
            .map(cap_reason)
            .unwrap_or_default()
    }

    fn peer_text(&self) -> String {
        match self.run.as_ref().map_or(0, |r| r.one_peer) {
            0 => String::new(),
            1 => ONE_PEER_WARNING.to_owned(),
            n => format!("{ONE_PEER_WARNING} ({n} times)"),
        }
    }

    /// P6-X44: a run is one round, so the text names no round.
    fn close_warning_text(&self) -> String {
        "Some transactions have not been sent yet. Close anyway?".to_owned()
    }
}

/// "label · REJf93…3anB3e", or the short address alone.
fn row_text(label: Option<&str>, address: &str) -> String {
    match label {
        Some(l) if !l.is_empty() => join_line(l, &short_address(address)),
        _ => short_address(address),
    }
}

/// The box's two lines as one ("Your first address · REJf93…3anB3e": the
/// box's accessible value and the list row), or the first alone.
fn join_line(what: &str, short: &str) -> String {
    if short.is_empty() {
        what.to_owned()
    } else {
        format!("{what} · {short}")
    }
}

/// An address shortened to its first and last six characters (P6-X35,
/// Michael: "the first 6 digits .... last 6"); a short string stays whole.
pub(crate) fn short_address(s: &str) -> String {
    let n = s.chars().count();
    if n <= 16 {
        return s.to_owned();
    }
    let head: String = s.chars().take(6).collect();
    let tail: String = s.chars().skip(n - 6).collect();
    format!("{head}…{tail}")
}

/// "1 input" / "2,431 inputs".
fn count(n: u32, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{} {many}", group_digits(u64::from(n)))
    }
}

/// P6-X44 (Michael 11-26, his words): the notice after a run that sent
/// transactions while its plan had more rounds (C4: whatever its end) or
/// (P6-X47b) counted inputs not confirmed yet. The CLI prints the same line.
pub const RUN_AGAIN_WARNING: &str = "Warning: Some outputs were below your chosen consolidation threshold. If you want to complete consolidation, you must wait for these transactions to confirm (usually 1 block) and then run the consolidation process again.";

/// `m:ss` (107 s → "1:47"; the CLI's form).
#[must_use]
pub fn mm_ss(secs: i64) -> String {
    let secs = secs.max(0);
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The summary's note for inputs that cost at least their own value to
/// spend (Michael, 11-26; he may still change it): one input, several.
const UNECONOMIC_NOTE: (&str, &str) = (
    "is worth less than the fee to move it, so it stays",
    "are worth less than the fee to move them, so they stay",
);

/// The summary line from Core's plan, in Michael's words (P6-X35, 11-26),
/// about THIS RUN, which is round 1 of the plan (P6-X44, one round per
/// run): round 1's inputs, transactions and fee. P6-X68 (launch-week
/// item): the sentence says what ONE run does, with the plan's own numbers.
/// One transaction: "This run: 1 transaction, combining 500 inputs into
/// one output. Fee Estimate: 0.00074046 RTM."; several: "This run: 5
/// transactions, each combining up to 487 inputs into one output. Fee
/// Estimate: 0.0036 RTM." — "up to N" is the round's biggest share
/// (ceil(inputs / txs)), since Core spreads the round's inputs over its
/// transactions and the last one can carry fewer. A plan of two or more
/// rounds adds "Run again after they confirm to combine those." (the same
/// condition as [`ONE_RUN_NOTE`]). "into one output" is fixed: each
/// transaction makes one. Then the inputs left out: "12 inputs are worth
/// less than the fee to move them, so they stay.". An empty plan says
/// "Nothing to consolidate under 200 RTM." and the same notes (all inputs
/// unconfirmed: waiting for a block helps).
#[must_use]
pub fn summary_line(p: &ConsolidationPlan) -> String {
    let under = rtm_display(p.threshold_sats);
    let mut s = if p.id.is_none() || p.empty.is_some() {
        format!("Nothing to consolidate under {under} RTM.")
    } else {
        let (txs, fee) = round_one(p);
        let inputs = p.rounds.first().map_or(0, |r| r.inputs);
        let what = if txs <= 1 {
            format!(
                "This run: 1 transaction, combining {} into one output.",
                count(inputs, "input", "inputs")
            )
        } else {
            // The biggest per-transaction share (the round's inputs spread
            // over its transactions): ceil(inputs / txs).
            let n = inputs.div_ceil(txs);
            format!(
                "This run: {} transactions, each combining up to {} into one output.",
                group_digits(u64::from(txs)),
                count(n, "input", "inputs")
            )
        };
        let mut s = what;
        if p.rounds.len() > 1 {
            s.push_str(" Run again after they confirm to combine those.");
        }
        s.push_str(&format!(" Fee Estimate: {}.", amount_string(fee)));
        s
    };
    for (n, (one, many)) in [
        (p.skipped_uneconomic, UNECONOMIC_NOTE),
        (
            p.skipped_unconfirmed,
            ("is not confirmed yet", "are not confirmed yet"),
        ),
        (p.left_for_next_run, LEFT_NOTE),
    ] {
        if n > 0 {
            let what = if n == 1 { one } else { many };
            s.push_str(&format!(" {} {what}.", count(n, "input", "inputs")));
        }
    }
    s
}

/// P6-X44: what a run sends — round 1's transactions and fee (`p.coins`
/// is already round 1's inputs). A later round is never signed or sent.
fn round_one(p: &ConsolidationPlan) -> (u32, u64) {
    p.rounds.first().map_or((0, 0), |r| (r.txs, r.fee_sats))
}

/// The review sheet's note for a plan of two or more rounds ("" otherwise;
/// P6-X44): one run will not finish it. The run's end says the same in
/// [`RUN_AGAIN_WARNING`].
pub const ONE_RUN_NOTE: &str = "One run will not finish consolidation: some of the new outputs will still be under the threshold. After this run, wait for its transactions to confirm (usually 1 block), then run the consolidation tool again.";

/// [`ONE_RUN_NOTE`] for a plan of two or more rounds, else "".
#[must_use]
pub fn rounds_warning(p: &ConsolidationPlan) -> String {
    if p.rounds.len() < 2 {
        String::new()
    } else {
        ONE_RUN_NOTE.to_owned()
    }
}

/// The end of a run in plain words. P6-X61 (X53-d1 N1): with no input
/// known unchanged (every transaction not sent may still have reached the
/// network: the reason line's caution says to check Activity) the texts
/// make no "unchanged" claim.
fn end_text(end: ConsolidationEnd, sent: u32, total: u32, coins_unchanged: u32) -> String {
    match end {
        ConsolidationEnd::Completed => after_text(sent),
        ConsolidationEnd::Partial if coins_unchanged == 0 => {
            let k = total.saturating_sub(sent);
            if k == 1 {
                format!("{sent} of {total} combined; 1 transaction was not accepted")
            } else {
                format!("{sent} of {total} combined; {k} transactions were not accepted")
            }
        }
        // 039: "4 of 5 combined; 1 transaction was not accepted: its 600
        // inputs are unchanged".
        ConsolidationEnd::Partial => {
            let k = total.saturating_sub(sent);
            let coins = count(coins_unchanged, "input", "inputs");
            if k == 1 {
                let verb = if coins_unchanged == 1 { "is" } else { "are" };
                format!(
                    "{sent} of {total} combined; 1 transaction was not accepted: its {coins} {verb} unchanged"
                )
            } else {
                let verb = if coins_unchanged == 1 { "is" } else { "are" };
                format!(
                    "{sent} of {total} combined; {k} transactions were not accepted: their {coins} {verb} unchanged"
                )
            }
        }
        ConsolidationEnd::Stopped if coins_unchanged == 0 => {
            format!("Stopped: {sent} of {total} transactions went out. The rest were not sent")
        }
        ConsolidationEnd::Stopped => format!(
            "Stopped: {sent} of {total} transactions went out. The rest were not sent; their inputs are unchanged"
        ),
        ConsolidationEnd::Failed if coins_unchanged == 0 => format!(
            "The run stopped: {sent} of {total} transactions went out. The rest were not sent"
        ),
        ConsolidationEnd::Failed => format!(
            "The run stopped: {sent} of {total} transactions went out. The rest were not sent; their inputs are unchanged"
        ),
    }
}

/// The summary's note for the inputs past round 1's cap (P6-X35): one
/// input, several.
const LEFT_NOTE: (&str, &str) = ("is left for the next run", "are left for the next run");

/// P6-X61 C2: "250 inputs are left for the next run." — the review
/// summary's sentence, at the end of a run whose plan left inputs past the
/// cap.
fn left_note(n: u32) -> String {
    let (one, many) = LEFT_NOTE;
    format!(
        "{} {}.",
        count(n, "input", "inputs"),
        if n == 1 { one } else { many }
    )
}

/// 039 "Afterwards": "5 transactions sent. They appear in Activity as
/// transfers to yourself."
#[must_use]
pub fn after_text(sent: u32) -> String {
    if sent == 1 {
        "1 transaction sent. It appears in Activity as a transfer to yourself.".to_owned()
    } else {
        format!(
            "{} transactions sent. They appear in Activity as transfers to yourself.",
            group_digits(u64::from(sent))
        )
    }
}

fn state_word(s: ConsolidationTxState) -> &'static str {
    match s {
        ConsolidationTxState::Queued => "Waiting",
        ConsolidationTxState::Sent => "Sent",
        ConsolidationTxState::Confirmed => "Confirmed",
        ConsolidationTxState::TimedOut => "Not confirmed in time",
        ConsolidationTxState::NotAccepted => "Not accepted",
        ConsolidationTxState::NotSent => "Not sent",
    }
}

/// The runner's last reason as one line: control characters (a peer's
/// text may carry a newline) become spaces, runs of spaces collapse, and
/// the line is capped at [`REASON_CAP`] characters. P6-X61 (X53-d1 N1):
/// a reason that ends with Core's caution sentence keeps that sentence
/// whole and the part before it is capped instead, so "check Activity
/// before sending again" is never cut off.
#[must_use]
pub fn cap_reason(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let caution = format!(" {}.", rl_core::broadcast::MAY_STILL_GO_THROUGH);
    if let Some(head) = line.strip_suffix(caution.as_str())
        && line.chars().count() > REASON_CAP
    {
        let room = REASON_CAP.saturating_sub(caution.chars().count());
        let cut: String = head.chars().take(room).collect();
        return format!("{cut}…{caution}");
    }
    if line.chars().count() > REASON_CAP {
        let mut cut: String = line.chars().take(REASON_CAP).collect();
        cut.push('…');
        cut
    } else {
        line
    }
}

/// A plan refusal in plain words (V29a's pattern).
fn plan_error_text(e: &CoreError) -> String {
    match e {
        CoreError::Other(m) if m.starts_with("Enter an amount above zero") => {
            THRESHOLD_ERROR.to_owned()
        }
        CoreError::Other(m) if m.starts_with("Choose one of this wallet's own addresses") => {
            "Choose one of this wallet's own addresses".to_owned()
        }
        CoreError::Other(m) if m.starts_with("An input consolidation is already running") => {
            "An input consolidation is already running".to_owned()
        }
        CoreError::WalletLocked => {
            "Combining inputs needs this wallet's keys. A watch-only wallet can't combine inputs"
                .to_owned()
        }
        CoreError::FeeTooLow => {
            "The fee is too low for the network. Choose a higher fee".to_owned()
        }
        CoreError::StillSyncing => STILL_SYNCING.to_owned(),
        _ => "Couldn't plan the consolidation. Try again".to_owned(),
    }
}

/// A confirm refusal in plain words: nothing was sent, and the card plans
/// again (V29a's pattern).
fn confirm_refusal_text(e: &CoreError) -> String {
    match e {
        CoreError::Other(m) if m.starts_with("The coins changed since this plan was made") => {
            "The inputs changed since this plan was made. Nothing was sent. Review it again"
                .to_owned()
        }
        CoreError::Other(m) if m.starts_with("An input consolidation is already running") => {
            "An input consolidation is already running. Nothing was sent".to_owned()
        }
        // P6-X88c C2: a refused CONSOLIDATION confirm (a round-1 coin locked
        // after the plan) gets its own line; Send's refusal keeps its own
        // text (that one is a draft error, shown elsewhere).
        CoreError::CollateralLocked { .. } => {
            "A coin in this plan is a locked smartnode collateral. Nothing was sent.".to_owned()
        }
        CoreError::UnknownDraft => {
            "This plan expired or was replaced. Nothing was sent. Review it again".to_owned()
        }
        CoreError::WalletLocked => "The wallet locked. Nothing was sent".to_owned(),
        _ => "Nothing was sent. Review the plan and try again".to_owned(),
    }
}

/// Write the `Tools` global from the VM.
pub fn sync_to_global(app: &App, vm: &mut ToolsVm) {
    let g = app.global::<ToolsGlobal>();
    g.set_threshold_error(vm.threshold_error.as_str().into());
    let (what, short) = vm.destination_lines();
    g.set_destination_title(what.into());
    g.set_destination_short(short.into());
    g.set_destination_text(vm.destination_text().into());
    g.set_destination_open(vm.dest_open);
    let rows = vm.destination_rows();
    if rows != vm.pushed_dest {
        let model: Vec<SharedString> = rows.iter().map(|r| r.as_str().into()).collect();
        g.set_destination_rows(ModelRc::new(VecModel::from(model)));
        vm.pushed_dest = rows;
    }
    g.set_destination_sel(vm.destination_sel());
    g.set_preset_index(match vm.preset {
        FeePreset::Minimum => 0,
        FeePreset::Priority => 1,
        FeePreset::Custom => 2,
    });
    let custom = vm.custom_rate.unwrap_or(0);
    g.set_rate_text(match (vm.preset, vm.custom_rate) {
        (FeePreset::Custom, None) => SharedString::from("Custom"),
        (p, _) => p.rate_text(custom).into(),
    });
    g.set_custom_error(vm.custom_error.as_str().into());
    g.set_summary(vm.summary().into());
    g.set_notice(vm.notice_text().into());
    g.set_start_enabled(vm.can_start());

    // P6-X81: the Dust section (its own global, tools-dust.slint).
    let d = app.global::<ToolsDustGlobal>();
    d.set_include_dust(vm.include_dust);
    let dust = vm.dust_rows();
    if dust != vm.pushed_dust {
        let model: Vec<ToolsDustRow> = dust
            .iter()
            .map(|(address, amount, status)| ToolsDustRow {
                address: address.as_str().into(),
                amount: amount.as_str().into(),
                status: status.as_str().into(),
            })
            .collect();
        d.set_dust_rows(ModelRc::new(VecModel::from(model)));
        vm.pushed_dust = dust;
    }

    // The review sheet (from the plan the sheet opened on).
    g.set_review_open(vm.review_open);
    let rounds_rows: Vec<String> = Vec::new();
    if let Some(p) = vm.plan.as_ref().filter(|_| vm.review_open) {
        // P6-X44: the sheet describes this run (round 1 of the plan).
        let (txs, fee) = round_one(p);
        g.set_review_coins(count(p.coins, "input", "inputs").into());
        g.set_review_total_in(amount_string(p.total_in_sats).into());
        g.set_review_txs(group_digits(u64::from(txs)).into());
        g.set_review_fee(amount_string(fee).into());
        g.set_review_address(vm.show_address(&p.destination).into());
        // The line under "To": the label, else the destination's kind
        // (P6-X35); an unlabelled own address has none (no empty line).
        let label = match (&vm.destination, &p.destination_label) {
            (_, Some(l)) if !l.is_empty() => l.clone(),
            (Destination::Unused(_), _) => UNUSED_ADDRESS.to_owned(),
            (Destination::First, _) => FIRST_ADDRESS.to_owned(),
            _ => String::new(),
        };
        g.set_review_label(label.into());
        g.set_review_rounds(rounds_warning(p).into());
        g.set_review_total(
            format!(
                "Total leaving your wallet: {} (fees only)",
                amount_string(fee)
            )
            .into(),
        );
    }
    if rounds_rows != vm.pushed_rounds {
        let model: Vec<SharedString> = rounds_rows.iter().map(|r| r.as_str().into()).collect();
        g.set_review_round_rows(ModelRc::new(VecModel::from(model)));
        vm.pushed_rounds = rounds_rows;
    }
    if vm.wipe_boxes {
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        vm.wipe_boxes = false;
    }
    // P6-V47: what Confirm needs (the Send sheet's modes).
    g.set_unlocked(vm.auth == SheetAuth::Unlocked);
    g.set_code_shown(vm.auth == SheetAuth::Code);
    g.set_unlocked_text(vm.unlocked_text.as_str().into());
    g.set_confirm_error(vm.confirm_error.as_str().into());
    g.set_confirming(vm.confirming);

    // The progress view.
    g.set_progress_shown(vm.progress_shown());
    g.set_progress_title(vm.progress_title().into());
    let tx = vm.tx_rows();
    if tx != vm.pushed_tx {
        let model: Vec<ToolsTxRow> = tx
            .iter()
            .map(|(title, short, label)| ToolsTxRow {
                title: title.as_str().into(),
                short: short.as_str().into(),
                label: label.as_str().into(),
            })
            .collect();
        g.set_tx_rows(ModelRc::new(VecModel::from(model)));
        vm.pushed_tx = tx;
    }
    g.set_progress_reason(vm.reason_text().into());
    g.set_progress_peer(vm.peer_text().into());
    let ended = vm.run.as_ref().is_some_and(RunState::ended);
    g.set_stop_shown(
        vm.run
            .as_ref()
            .is_some_and(|r| !r.ended() && !r.stop_requested),
    );
    g.set_done_shown(ended);
    g.set_priority_shown(vm.priority_offered());

    // P6-X44: the "run again" notice.
    g.set_run_notice_shown(vm.run_notice_shown());
    g.set_run_notice_text(RUN_AGAIN_WARNING.into());

    // The close warning.
    g.set_close_warning_shown(vm.close_warning);
    g.set_close_warning_text(vm.close_warning_text().into());
}

// ---- the app VM's side ------------------------------------------------------

impl AppVm {
    /// Hand the Tools card its Core door (tests pass a fake; the production
    /// door is built from the Core handle in [`AppVm::new`]).
    pub fn set_tools_door(&mut self, door: Arc<dyn ToolsDoor>) {
        self.tools_door = Some(door);
    }

    /// The Tools card's state (a read-only test hook).
    #[must_use]
    pub fn tools(&self) -> &ToolsVm {
        &self.tools
    }

    /// Push the card's state into the `Tools` global.
    pub(super) fn sync_tools(&mut self) {
        sync_to_global(&self.app, &mut self.tools);
    }

    /// Entering the Tools page: plan at once (the card is ready) and load
    /// the destination list and the Dust list (P6-X81).
    pub(super) fn enter_tools(&mut self) {
        self.tools.schedule_now();
        self.issue_tools_addresses();
        self.issue_tools_dust();
    }

    /// The 200 ms tick: the debounced plan (on the Tools page only), the
    /// run's status poll (on every route — the close warning and the "run
    /// again" notice need it), and the page's refresh.
    pub(super) fn tools_tick(&mut self) {
        let on_tools = self.router.current() == Screen::Tools;
        if on_tools && let Some(req) = self.tools.plan_tick() {
            self.issue_tools_plan(req);
        }
        if self.tools.poll_tick() {
            self.issue_tools_status();
        }
        if on_tools {
            self.sync_tools();
        }
    }

    fn issue_tools_plan(&mut self, req: PlanRequest) {
        let Some(door) = self.tools_door.clone() else {
            self.tools.plan_unavailable(req.seq);
            return;
        };
        let tx = self.results_tx.clone();
        let seq = req.seq;
        door.plan(
            req.threshold_sats,
            req.destination,
            req.fee_rate,
            req.include_dust,
            Box::new(move |res| {
                let _ = tx.send(VmResult::Tools(ToolsResult::Plan { seq, res }));
            }),
        );
    }

    fn issue_tools_status(&mut self) {
        let Some(door) = self.tools_door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.status(Box::new(move |st| {
            let _ = tx.send(VmResult::Tools(ToolsResult::Status(st)));
        }));
    }

    fn issue_tools_addresses(&mut self) {
        let Some(door) = self.tools_door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.addresses(Box::new(move |res| {
            let _ = tx.send(VmResult::Tools(ToolsResult::Addresses(res)));
        }));
    }

    // P6-X81: the Dust list.

    /// The Dust list (on entering the page; after an Unfreeze / Sweep).
    fn issue_tools_dust(&mut self) {
        let Some(door) = self.tools_door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.list_dust(Box::new(move |res| {
            let _ = tx.send(VmResult::Tools(ToolsResult::DustList(res)));
        }));
    }

    /// One row's Unfreeze (the coin leaves the frozen set; the list
    /// refreshes behind it and the plan is re-run — the coin is no longer
    /// dust for an include-dust run).
    fn issue_tools_unfreeze(&mut self, txid: Txid, vout: u32) {
        let Some(door) = self.tools_door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.unfreeze(
            txid,
            vout,
            Box::new(move |res| {
                let _ = tx.send(VmResult::Tools(ToolsResult::Unfreeze {
                    op: (txid, vout),
                    res,
                }));
            }),
        );
    }

    /// One row's Sweep alone (that one coin by itself through the normal
    /// send review — a draft; nothing is broadcast).
    fn issue_tools_sweep(&mut self, txid: Txid, vout: u32) {
        let Some(door) = self.tools_door.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        door.sweep(
            txid,
            vout,
            Box::new(move |res| {
                let _ = tx.send(VmResult::Tools(ToolsResult::Sweep(res)));
            }),
        );
    }

    /// A Tools door result (from [`AppVm::pump_results`]).
    pub(super) fn apply_tools_result(&mut self, r: ToolsResult) {
        match r {
            ToolsResult::Plan { seq, res } => self.tools.apply_plan(seq, res),
            ToolsResult::Confirm(res) => {
                // P6-V47: the window shut under the sheet — the box shows
                // now (the VM's own `window_shut`), and the status is read
                // again (the Send sheet's `SpendWindowShut`).
                let window_shut = match &res {
                    Err(CoreError::SpendingWindowClosed) => Some(false),
                    Err(CoreError::SecondFactorRequired) => Some(true),
                    _ => None,
                };
                self.tools.apply_confirm(res);
                if let Some(code_required) = window_shut {
                    self.spend_window_shut(code_required);
                }
            }
            ToolsResult::Status(st) => self.tools.apply_status(st),
            ToolsResult::Stop(res) => self.tools.apply_stop(res),
            ToolsResult::Addresses(res) => {
                // P6-X17: a changed wallet file says so, and stays (the
                // Receive list's toast); the earlier rows stay as they are.
                if matches!(res, Err(CoreError::WalletFileChanged)) {
                    self.push_toast(super::wallet_file_changed_toast());
                }
                self.tools.apply_addresses(res);
            }
            ToolsResult::Unused(res) => {
                // P6-X17 round 2: the same toast for "Unused address".
                if matches!(res, Err(CoreError::WalletFileChanged)) {
                    self.push_toast(super::wallet_file_changed_toast());
                }
                self.tools.apply_unused(res);
            }
            ToolsResult::DustList(res) => {
                if matches!(res, Err(CoreError::WalletFileChanged)) {
                    self.push_toast(super::wallet_file_changed_toast());
                }
                self.tools.apply_dust_list(res);
            }
            ToolsResult::Unfreeze { op, res } => {
                let _ = op;
                if matches!(res, Err(CoreError::WalletFileChanged)) {
                    self.push_toast(super::wallet_file_changed_toast());
                }
                if res.is_ok() {
                    // The row left the list, and a plan (with the toggle on)
                    // no longer counts the coin: refresh both.
                    self.issue_tools_dust();
                    self.tools.schedule();
                }
            }
            ToolsResult::Sweep(res) => match res {
                Ok(draft) if !self.lock_screen_up() => {
                    // P6-X81: that one coin by itself through the normal
                    // send review — the shared sheet (route 10) over Tools.
                    self.open_sweep_draft(draft);
                }
                Ok(_) => {
                    // P6-X04 (119): a draft that lands after a lock opens
                    // nothing — the lock screen stays, the draft is dropped
                    // (Core forgot it when it locked).
                    self.drop_late_send_sheet();
                }
                Err(e) => {
                    self.push_toast(super::Toast {
                        kind: super::ToastKind::Error,
                        message: super::send::confirm_error_message(&e),
                        sticky: false,
                    });
                }
            },
        }
        self.sync_tools();
    }

    /// P6-X81: a Sweep-alone draft opens the shared send review (route 10)
    /// over the Tools page: the fee shows there, Confirm signs as for any
    /// send, and cancel / Escape returns to Tools. (The asset flow's
    /// [`Self::apply_asset_draft`] is the pattern: the push happens here —
    /// this result arrives through the pump, and the sync that follows
    /// writes the sheet route.)
    fn open_sweep_draft(&mut self, draft: Draft) {
        let Some(r) = &self.asset_review else {
            self.push_toast(super::Toast {
                kind: super::ToastKind::Error,
                message: "Send wiring missing".into(),
                sticky: false,
            });
            return;
        };
        // P6-X54 pattern (the asset flow's, applied to the plain sweep): the
        // sheet opens only over the Tools page — a draft that lands after
        // the user left (or with another sheet on top) is dropped (Core
        // expires it unused), like the plain flow's
        // [`super::send::apply_plain_draft`].
        if self.router.current() != Screen::Tools {
            self.push_toast(super::Toast {
                kind: super::ToastKind::Error,
                message: "The review sheet is busy with another send".into(),
                sticky: false,
            });
            return;
        }
        let mut rg = r.lock().unwrap_or_else(|p| p.into_inner());
        if rg.is_asset() || rg.confirming() || rg.building() {
            // The sheet is reviewing something else (an asset send, a
            // Confirm or a rebuild in flight): the draft is dropped (Core
            // expires it unused), like the plain flow's
            // [`super::send::apply_plain_draft`].
            drop(rg);
            self.push_toast(super::Toast {
                kind: super::ToastKind::Error,
                message: "The review sheet is busy with another send".into(),
                sticky: false,
            });
            return;
        }
        self.router.navigate(Screen::SendReview);
        rg.set_draft(draft);
        super::send::sync_review(&self.app, &mut rg);
        drop(rg);
        self.spend_sheet_opened();
    }

    // The screen's callbacks (wired in `wire_tools`). Each is a user input.

    fn tools_threshold_edited(&mut self, text: &str) {
        self.note_activity();
        self.tools.threshold_edited(text);
        self.sync_tools();
    }

    fn tools_destination_toggled(&mut self) {
        self.note_activity();
        if self.tools.destination_toggled() {
            self.issue_tools_addresses();
        }
        self.sync_tools();
    }

    fn tools_destination_picked(&mut self, row: i32) {
        self.note_activity();
        self.tools.destination_picked(row);
        self.sync_tools();
    }

    fn tools_unused_pressed(&mut self) {
        self.note_activity();
        if let Some(door) = self.tools_door.clone() {
            let tx = self.results_tx.clone();
            door.unused_address(Box::new(move |res| {
                let _ = tx.send(VmResult::Tools(ToolsResult::Unused(res)));
            }));
        }
    }

    fn tools_preset_changed(&mut self, index: i32) {
        self.note_activity();
        self.tools.preset_changed(index);
        self.sync_tools();
    }

    fn tools_custom_rate_edited(&mut self, text: &str) {
        self.note_activity();
        self.tools.custom_rate_edited(text);
        self.sync_tools();
    }

    // P6-X81: the Dust section.

    /// The "Include dust in consolidation" toggle flipped (its new value).
    fn tools_include_dust_toggled(&mut self, on: bool) {
        self.note_activity();
        self.tools.set_include_dust(on);
        self.sync_tools();
    }

    /// A row's "Unfreeze".
    fn tools_dust_unfreeze(&mut self, row: i32) {
        self.note_activity();
        if let Some((txid, vout)) = self.tools.dust_row(row) {
            self.issue_tools_unfreeze(txid, vout);
        }
        self.sync_tools();
    }

    /// A row's "Sweep alone" (the draft opens the shared send review).
    fn tools_dust_sweep(&mut self, row: i32) {
        self.note_activity();
        if let Some((txid, vout)) = self.tools.dust_row(row) {
            self.issue_tools_sweep(txid, vout);
        }
        self.sync_tools();
    }

    /// "Input Consolidation": the sheet opens in the mode Core last
    /// reported, and a fresh lock-status read goes out (P6-V47: the Send
    /// sheet's `spend_sheet_opened`).
    fn tools_start_pressed(&mut self) {
        self.note_activity();
        if self.tools.open_review() {
            self.spend_sheet_opened();
        }
        self.sync_tools();
    }

    fn tools_review_cancelled(&mut self) {
        self.note_activity();
        self.tools.cancel_review();
        self.sync_tools();
    }

    /// "Confirm and send": the box the sheet shows (P6-V47: the code box,
    /// the password box, or none with the row) is read straight into a
    /// `SecretString`, both boxes are wiped at once (the secret is never
    /// held twice), and Core signs the run (round 1) — through
    /// `open_spending_window` first for a code or a password.
    fn tools_confirm_pressed(&mut self) {
        self.note_activity();
        let g = self.app.global::<ToolsGlobal>();
        let proof = match self.tools.auth() {
            SheetAuth::Unlocked => ConsolidationProof::Unlocked,
            SheetAuth::Code => {
                ConsolidationProof::Code(SecretString::new(g.get_code().to_string()))
            }
            SheetAuth::Password => {
                ConsolidationProof::Password(SecretString::new(g.get_password().to_string()))
            }
        };
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        if proof.is_blank() {
            return;
        }
        let Some(id) = self.tools.begin_confirm() else {
            return;
        };
        match self.tools_door.clone() {
            Some(door) => {
                let tx = self.results_tx.clone();
                door.confirm(
                    id,
                    proof,
                    Box::new(move |res| {
                        let _ = tx.send(VmResult::Tools(ToolsResult::Confirm(res)));
                    }),
                );
            }
            None => self.tools.apply_confirm(Err(CoreError::NotStarted)),
        }
        self.sync_tools();
    }

    fn tools_stop_pressed(&mut self) {
        self.note_activity();
        if self.tools.stop_pressed()
            && let Some(door) = self.tools_door.clone()
        {
            let tx = self.results_tx.clone();
            door.stop(Box::new(move |res| {
                let _ = tx.send(VmResult::Tools(ToolsResult::Stop(res)));
            }));
        }
        self.sync_tools();
    }

    fn tools_done_pressed(&mut self) {
        self.note_activity();
        self.tools.done_pressed();
        self.sync_tools();
    }

    fn tools_priority_pressed(&mut self) {
        self.note_activity();
        self.tools.priority_pressed();
        self.sync_tools();
    }

    /// P6-X44: OK on the "run again" notice.
    fn tools_run_notice_closed(&mut self) {
        self.note_activity();
        self.tools.run_notice_closed();
        self.sync_tools();
    }

    fn tools_close_kept(&mut self) {
        self.note_activity();
        self.tools.close_kept();
        self.sync_tools();
    }

    fn tools_close_anyway(&mut self) {
        self.tools.close_anyway();
        self.sync_tools();
    }

    /// The window's close request: `true` = keep the window (the warning
    /// shows).
    fn tools_close_requested(&mut self) -> bool {
        let keep = self.tools.close_requested();
        self.sync_tools();
        keep
    }

    /// Send's "Open Input Consolidation" (finding 026 part b): Tools opens
    /// on top of the Send form (Back returns to it) with the card ready —
    /// `enter_tools` plans at once.
    pub fn open_consolidation_from_send(&mut self) {
        self.navigate(Screen::Tools);
    }

    /// The lock covers the app: the review sheet closes and its password and
    /// code boxes wipe; the progress view stays.
    pub(super) fn tools_on_lock(&mut self) {
        self.tools.on_lock();
        let g = self.app.global::<ToolsGlobal>();
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        self.sync_tools();
    }

    /// P6-X44 C2: the unlock took the lock screen off: a "run again" notice
    /// that came while it was locked shows now, over the page the unlock
    /// returned to, and takes the focus.
    pub(super) fn tools_on_unlock(&mut self) {
        self.tools.on_unlock();
        self.sync_tools();
    }

    /// P6-V47: the sheet's "Lock now" (the row, the Send sheet's button):
    /// the wallet locks through the lock button's path, which closes the
    /// sheet and wipes its boxes ([`Self::tools_on_lock`]).
    fn tools_lock_now_pressed(&mut self) {
        if self.tools.confirming {
            return;
        }
        self.lock_pressed();
    }

    /// P6-V47: the Tools review sheet follows Core's lock status (from
    /// `push_spend`, while the sheet is open on the Tools page): the mode —
    /// kept while a confirm is in flight (Core checks the window once,
    /// before signing) — and the row's countdown text.
    pub(super) fn tools_follow_spend(&mut self, auth: SheetAuth, second_factor: bool, row: String) {
        if self.router.current() != Screen::Tools || !self.tools.review_open {
            return;
        }
        let mut changed = false;
        if !self.tools.confirming {
            changed |= self.tools.set_auth(auth, second_factor);
        }
        if self.tools.auth == SheetAuth::Unlocked {
            changed |= self.tools.set_unlocked_text(row);
        }
        if changed {
            self.sync_tools();
        }
    }

    /// P6-V47: the Tools review sheet shows its "Unlocked" row (the 200 ms
    /// tick then keeps its countdown and re-reads a window that ran out).
    pub(super) fn tools_row_shown(&self) -> bool {
        self.router.current() == Screen::Tools
            && self.tools.review_open
            && self.tools.auth == SheetAuth::Unlocked
    }

    /// Escape on the Tools card: the close warning, the review sheet and
    /// the destination list close first (each like its own Cancel).
    /// `true` = handled.
    pub(super) fn tools_escape(&mut self) -> bool {
        if self.tools.close_warning {
            self.tools.close_kept();
            self.sync_tools();
            return true;
        }
        // P6-X44: the "run again" notice closes like its OK, on any route
        // where it shows (C2: not while a lock holds it).
        if self.tools.run_notice_shown() {
            self.tools.run_notice_closed();
            self.sync_tools();
            return true;
        }
        if self.router.current() != Screen::Tools {
            return false;
        }
        if self.tools.review_open {
            if !self.tools.confirming {
                self.tools.cancel_review();
            }
            self.sync_tools();
            return true;
        }
        if self.tools.dest_open {
            self.tools.dest_open = false;
            self.sync_tools();
            return true;
        }
        false
    }

    /// A Core warning: `true` when the Tools card folded it (no toast).
    pub(super) fn tools_fold_warning(&mut self, w: &CoreWarning) -> bool {
        let folded = self.tools.fold_warning(w);
        if folded {
            self.sync_tools();
        }
        folded
    }

    /// The balances moved: a shown card plans again (its coins changed).
    pub(super) fn tools_balances_changed(&mut self) {
        if self.router.current() == Screen::Tools {
            self.tools.schedule();
        }
    }
}

/// Wire the Tools screen's callbacks and Send's "Open Input Consolidation"
/// to the app VM.
pub fn wire_tools(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<ToolsGlobal>();
    let v = vm.clone();
    g.on_threshold_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.tools_threshold_edited(t.as_str()));
    });
    let v = vm.clone();
    g.on_destination_toggled(move || with_vm(&v, AppVm::tools_destination_toggled));
    let v = vm.clone();
    g.on_destination_picked(move |row| with_vm(&v, |vm| vm.tools_destination_picked(row)));
    let v = vm.clone();
    g.on_unused_pressed(move || with_vm(&v, AppVm::tools_unused_pressed));
    let v = vm.clone();
    g.on_preset_changed(move |i| with_vm(&v, |vm| vm.tools_preset_changed(i)));
    let v = vm.clone();
    g.on_custom_rate_edited(move |t: SharedString| {
        with_vm(&v, |vm| vm.tools_custom_rate_edited(t.as_str()));
    });
    // P6-X81: the Dust section (its own global, tools-dust.slint).
    let d = app.global::<ToolsDustGlobal>();
    let v = vm.clone();
    d.on_include_dust_toggled(move |on| with_vm(&v, |vm| vm.tools_include_dust_toggled(on)));
    let v = vm.clone();
    d.on_dust_unfreeze(move |row| with_vm(&v, |vm| vm.tools_dust_unfreeze(row)));
    let v = vm.clone();
    d.on_dust_sweep(move |row| with_vm(&v, |vm| vm.tools_dust_sweep(row)));
    let v = vm.clone();
    g.on_start_pressed(move || with_vm(&v, AppVm::tools_start_pressed));
    let v = vm.clone();
    g.on_review_cancelled(move || with_vm(&v, AppVm::tools_review_cancelled));
    let v = vm.clone();
    g.on_confirm_pressed(move || with_vm(&v, AppVm::tools_confirm_pressed));
    let v = vm.clone();
    g.on_lock_now_pressed(move || with_vm(&v, AppVm::tools_lock_now_pressed));
    let v = vm.clone();
    g.on_stop_pressed(move || with_vm(&v, AppVm::tools_stop_pressed));
    let v = vm.clone();
    g.on_done_pressed(move || with_vm(&v, AppVm::tools_done_pressed));
    let v = vm.clone();
    g.on_priority_pressed(move || with_vm(&v, AppVm::tools_priority_pressed));
    let v = vm.clone();
    g.on_run_notice_closed(move || with_vm(&v, AppVm::tools_run_notice_closed));
    let v = vm.clone();
    g.on_close_kept(move || with_vm(&v, AppVm::tools_close_kept));
    // "Close anyway": the flag first (the VM lock is released before the
    // close request re-enters the guard below), then the system close.
    let v = vm.clone();
    let weak = app.as_weak();
    g.on_close_anyway(move || {
        with_vm(&v, AppVm::tools_close_anyway);
        if let Some(app) = weak.upgrade() {
            crate::window::request_close(app.window());
        }
    });
    // Finding 026 part b: Send's refusal offers the Tools card.
    let v = vm.clone();
    app.global::<SendForm>()
        .on_open_consolidation(move || with_vm(&v, AppVm::open_consolidation_from_send));
}

/// The window's close request (spec §3.3): while a transaction is still
/// `Queued` the window stays open and the warning shows; otherwise (or after
/// "Close anyway") `on_close` runs (bootstrap's Core stop) and the window
/// hides.
pub fn install_close_guard(
    app: &Rc<App>,
    vm: &Rc<Mutex<AppVm>>,
    mut on_close: impl FnMut() + 'static,
) {
    let v = vm.clone();
    app.window().on_close_requested(move || {
        // `try_lock`: a close request that re-enters while the VM is held
        // (never expected) closes rather than dead-locking the window.
        let keep = match v.try_lock() {
            Ok(mut guard) => guard.tools_close_requested(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().tools_close_requested(),
            Err(std::sync::TryLockError::WouldBlock) => {
                tracing::warn!("tools: close request while the VM is busy; closing");
                false
            }
        };
        if keep {
            CloseRequestResponse::KeepWindowShown
        } else {
            on_close();
            CloseRequestResponse::HideWindow
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Params;
    use rl_core::api::ConsolidationRound;

    fn plan(rounds: &[(u32, u64)]) -> ConsolidationPlan {
        ConsolidationPlan {
            id: Some(PlanId(1)),
            threshold_sats: 200 * 100_000_000,
            destination: Address::parse("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", &Params::MAINNET)
                .expect("the mainnet vector parses"),
            destination_label: None,
            fee_rate_sats_per_vb: 1,
            coins: 2_431,
            total_in_sats: 123_450_000_000,
            total_fee_sats: 360_000,
            // Round 1 spends the coins, a later round the outputs before it.
            rounds: rounds
                .iter()
                .scan(2_431, |inputs, &(txs, fee_sats)| {
                    let r = ConsolidationRound {
                        txs,
                        inputs: *inputs,
                        fee_sats,
                    };
                    *inputs = txs;
                    Some(r)
                })
                .collect(),
            result_coins: 5,
            skipped_uneconomic: 12,
            skipped_unconfirmed: 0,
            left_for_next_run: 0,
            remaining_under_threshold: 0,
            empty: None,
        }
    }

    /// P6-X35 (11-26) on 039's numbers; P6-X68: the
    /// sentence says what ONE run does, with the plan's own numbers.
    #[test]
    fn the_summary_line_is_finding_039s_example() {
        // 2,431 inputs over 5 transactions: the biggest share is
        // ceil(2431/5) = 487.
        assert_eq!(
            summary_line(&plan(&[(5, 360_000)])),
            "This run: 5 transactions, each combining up to 487 inputs into one output. Fee Estimate: 0.0036 RTM. 12 inputs are worth less than the fee to move them, so they stay."
        );
        let mut more = plan(&[(5, 300_000), (1, 60_000)]);
        more.result_coins = 1;
        more.skipped_uneconomic = 1;
        more.skipped_unconfirmed = 3;
        more.left_for_next_run = 2;
        // P6-X44: a two-round plan's line is about round 1 (5 transactions,
        // 0.003 RTM), not the plan's 6 transactions and 0.0036 RTM, and it
        // says the run must repeat (P6-X68). Red: the sums over every round.
        assert_eq!(
            summary_line(&more),
            "This run: 5 transactions, each combining up to 487 inputs into one output. Run again after they confirm to combine those. Fee Estimate: 0.003 RTM. 1 input is worth less than the fee to move it, so it stays. 3 inputs are not confirmed yet. 2 inputs are left for the next run."
        );
        let mut one = plan(&[(1, 74_046)]);
        one.coins = 500;
        one.rounds[0].inputs = 500;
        one.total_in_sats = 45_640_000_623_425;
        one.total_fee_sats = 74_046;
        one.result_coins = 1;
        one.skipped_uneconomic = 0;
        assert_eq!(
            summary_line(&one),
            "This run: 1 transaction, combining 500 inputs into one output. Fee Estimate: 0.00074046 RTM."
        );
        assert_eq!(
            short_address("REJf93ABCDEFGHJKLMNPQRSTUVW3anB3e"),
            "REJf93…3anB3e"
        );
    }

    /// P6-X68: the preview text with the stand-in door's real plan numbers
    /// (the tools scenes' plan of 11-26: round 1 = 3 transactions over
    /// 1,300 coins, fee 192,600 sats; round 2 waits for round 1's outputs).
    #[test]
    fn the_summary_line_uses_the_plan_numbers() {
        let mut two = plan(&[(3, 192_600), (1, 60_000)]);
        two.rounds[0].inputs = 1_300;
        two.skipped_uneconomic = 0;
        // ceil(1300/3) = 434.
        assert_eq!(
            summary_line(&two),
            "This run: 3 transactions, each combining up to 434 inputs into one output. Run again after they confirm to combine those. Fee Estimate: 0.001926 RTM."
        );
    }

    /// P6-X35 C4: an empty plan says what was left out too (all inputs
    /// unconfirmed: waiting for a block helps). Red: the early return
    /// before the skip notes gave "Nothing to consolidate under 200 RTM."
    /// alone.
    #[test]
    fn an_empty_plan_says_what_was_left_out() {
        let mut empty = plan(&[]);
        empty.id = None;
        empty.empty = Some(rl_core::api::ConsolidationEmpty::NoCoins);
        empty.skipped_uneconomic = 0;
        assert_eq!(
            summary_line(&empty),
            "Nothing to consolidate under 200 RTM."
        );
        empty.skipped_unconfirmed = 7;
        assert_eq!(
            summary_line(&empty),
            "Nothing to consolidate under 200 RTM. 7 inputs are not confirmed yet."
        );
        // The threshold is the plan's own (P6-X68: it no longer appears in
        // the sentence — the card title shows it).
        let mut one = plan(&[(1, 74_046)]);
        one.threshold_sats = 150_050_000_000;
        one.skipped_uneconomic = 0;
        one.result_coins = 1;
        assert_eq!(
            summary_line(&one),
            "This run: 1 transaction, combining 2,431 inputs into one output. Fee Estimate: 0.00074046 RTM."
        );
    }

    /// P6-X44: a plan of two or more rounds gets the one-run note on the
    /// review sheet; a one-round plan none.
    #[test]
    fn the_review_note_says_one_run_will_not_finish_a_longer_plan() {
        assert_eq!(
            rounds_warning(&plan(&[(5, 1), (1, 1)])),
            "One run will not finish consolidation: some of the new outputs will still be under the threshold. After this run, wait for its transactions to confirm (usually 1 block), then run the consolidation tool again."
        );
        assert_eq!(rounds_warning(&plan(&[(5, 1)])), "");
    }

    #[test]
    fn the_last_reason_is_one_capped_line() {
        assert_eq!(cap_reason("bad\ntx\r\n  fee"), "bad tx fee");
        let long = "x".repeat(300);
        let capped = cap_reason(&long);
        assert_eq!(capped.chars().count(), REASON_CAP + 1);
        assert!(capped.ends_with('…'));
    }

    /// P6-X61 (X53-d1 N1): a long reason ending with Core's caution keeps
    /// the caution whole and caps the part before it, at the same length.
    /// Red: the plain cap cut "check Activity before sending again" off.
    #[test]
    fn a_capped_reason_keeps_the_caution_whole() {
        use rl_core::broadcast::{MAY_STILL_GO_THROUGH, REFUSED_BY_TWO_PEERS};
        let caution = format!(" {MAY_STILL_GO_THROUGH}.");
        let long = format!("{REFUSED_BY_TWO_PEERS} (tx: txn-already-known).{caution}");
        assert!(long.chars().count() > REASON_CAP, "the case needs a cap");
        let capped = cap_reason(&long);
        assert!(capped.ends_with(&format!("…{caution}")), "{capped:?}");
        assert!(
            capped.starts_with("Two network peers refused"),
            "{capped:?}"
        );
        assert_eq!(capped.chars().count(), REASON_CAP + 1, "{capped:?}");
        let short = format!("Refused (x).{caution}");
        assert_eq!(cap_reason(&short), short, "short: as it is");
    }

    #[test]
    fn the_end_texts_say_how_many_went_out() {
        assert_eq!(
            end_text(ConsolidationEnd::Partial, 4, 5, 600),
            "4 of 5 combined; 1 transaction was not accepted: its 600 inputs are unchanged"
        );
        assert_eq!(
            end_text(ConsolidationEnd::Completed, 5, 5, 0),
            "5 transactions sent. They appear in Activity as transfers to yourself."
        );
        assert!(end_text(ConsolidationEnd::Failed, 2, 5, 0).contains("2 of 5"));
        assert!(end_text(ConsolidationEnd::Stopped, 1, 3, 0).contains("1 of 3"));
    }

    /// P6-X61 (X53-d1 N1): when no input is known unchanged (a refused
    /// retry may still go through), the end makes no "unchanged" claim;
    /// with some, the words are as before. Red: "its 0 inputs are
    /// unchanged" and "their inputs are unchanged".
    #[test]
    fn an_end_with_no_input_known_unchanged_does_not_say_unchanged() {
        use ConsolidationEnd::{Failed, Partial, Stopped};
        for (end, sent, total, text) in [
            (
                Partial,
                4,
                5,
                "4 of 5 combined; 1 transaction was not accepted",
            ),
            (
                Partial,
                3,
                5,
                "3 of 5 combined; 2 transactions were not accepted",
            ),
            (
                Failed,
                0,
                1,
                "The run stopped: 0 of 1 transactions went out. The rest were not sent",
            ),
            (
                Stopped,
                1,
                2,
                "Stopped: 1 of 2 transactions went out. The rest were not sent",
            ),
        ] {
            assert_eq!(end_text(end, sent, total, 0), text, "{end:?}");
            assert!(
                end_text(end, sent, total, 600).ends_with(" unchanged"),
                "{end:?}"
            );
        }
    }

    /// P6-X61 C2: the end's note is the summary's own sentence.
    #[test]
    fn the_left_note_is_the_summary_sentence() {
        assert_eq!(left_note(1), "1 input is left for the next run.");
        assert_eq!(left_note(2_500), "2,500 inputs are left for the next run.");
        let mut p = plan(&[(100, 1_000)]);
        p.left_for_next_run = 2_500;
        assert!(summary_line(&p).ends_with(&format!(" {}", left_note(2_500))));
    }

    /// P6-X61: Core's "still syncing" refusal is the wait notice.
    #[test]
    fn a_still_syncing_refusal_is_the_wait_notice() {
        assert_eq!(plan_error_text(&CoreError::StillSyncing), STILL_SYNCING);
    }

    /// P6-X88c C2: a refused CONSOLIDATION confirm shows its own line, not
    /// Send's "Not enough funds: this send needs…" (a round-1 coin locked
    /// after the plan is refused before anything is signed). Send's own
    /// refusal text is untouched.
    #[test]
    fn a_refused_consolidation_confirm_names_the_locked_collateral() {
        let e = CoreError::CollateralLocked {
            outpoint: rl_core::OutPoint {
                txid: Txid::ZERO,
                vout: 0,
            },
        };
        assert_eq!(
            confirm_refusal_text(&e),
            "A coin in this plan is a locked smartnode collateral. Nothing was sent."
        );
        // The catch-all and the other arms are unchanged.
        assert_eq!(
            confirm_refusal_text(&CoreError::UnknownDraft),
            "This plan expired or was replaced. Nothing was sent. Review it again"
        );
        assert_eq!(
            confirm_refusal_text(&CoreError::WalletLocked),
            "The wallet locked. Nothing was sent"
        );
    }
}
