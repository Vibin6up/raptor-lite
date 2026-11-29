//! The round runner of an input consolidation (P6-V24b; finding 039 C4,
//! consolidation spec §3).
//!
//! [`RunState`] is a pure state machine over a confirmed run's signed
//! transactions. [`RunState::step`] reads the ledger's view of each sent
//! transaction through a closure (the tests script it) and says what to do
//! next; [`RunState::record`] takes a broadcast's outcome. Time is an
//! argument everywhere, so the tests are instant.
//!
//! [`spawn`] starts the thin thread loop ([`drive`]): lock, step, unlock;
//! broadcast through the wired broadcaster with the lock released; lock,
//! record, emit. A wait lasts up to 5 s and a tip, a transaction change or
//! a consolidation event ends it early, but correctness never depends on an
//! event: every step re-reads `Ledger::status_of`. The thread notes the
//! Core generation at start and ends silently when it changed or the
//! runtime is gone, like a stale driver thread.
//!
//! P6-X44 (the owner, 11-26): a run is ONE round. Confirm signs and installs
//! round-1 transactions only (wallet coins in, no parents), so a run ends
//! with its last broadcast and never waits for a block. The parent rules
//! below (rules 3 to 5) stay as the state machine's definition and are
//! proven on scripted runs, but `install` refuses a run that has a
//! dependant ([`RunState::has_dependants`]): no confirmed run reaches them.
//!
//! Every transaction was signed at confirm, so nothing here reads a key and
//! a lock does not stop a run. Nothing of a run is on disk: a sent
//! transaction becomes an ordinary own row through the wired broadcaster
//! (accepted and unconfirmed outcomes alike, finding 040).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rl_primitives::tx::{OutPoint, RawTx, Txid};
use rl_wallet::ledger::TxStatus as LedgerStatus;
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use super::{ConsolidationSlot, n32};
use crate::api::{
    ConsolidationEnd, ConsolidationProgress, ConsolidationStatus, ConsolidationTx,
    ConsolidationTxState as S, CoreError, Event, RunId,
};
use crate::broadcast::Broadcaster;
use crate::wallet_runtime::CoreRuntime;

/// A sent transaction that is in no block after more than this is
/// `TimedOut` (finding 039: 30 minutes). It stays an ordinary pending
/// transaction of the wallet (rebroadcast, the 48 h rule).
pub(super) const TIMEOUT_SECS: i64 = 30 * 60;
/// The next block is expected this long after the later of the last
/// broadcast and the last new tip (the 2-minute block time).
pub(super) const BLOCK_SECS: i64 = 120;
/// A broadcast that failed for any reason but a rejection is tried this
/// many more times…
pub(super) const RETRIES: u8 = 2;
/// …this far apart.
pub(super) const RETRY_SECS: i64 = 5;
/// The longest wait between two steps.
pub(super) const POLL_SECS: i64 = 5;
/// How often a wait looks at the event bus.
const WAIT_SLICE: Duration = Duration::from_millis(200);

/// The text a run keeps when no broadcaster is wired at send time (confirm
/// checked one; a test may have taken it away).
const NO_BROADCASTER: &str = "no broadcaster wired";

/// What the loop does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Broadcast transaction `i` (it is in flight until [`RunState::record`]).
    Broadcast(usize),
    /// Nothing to send now: wait for a block or a retry.
    Wait,
    /// The run has ended.
    Done,
}

/// One signed transaction of a run.
pub(super) struct RunTx {
    /// From 1.
    pub(super) round: u32,
    pub(super) raw: RawTx,
    pub(super) txid: Txid,
    pub(super) inputs: Vec<OutPoint>,
    /// Wallet coins it spends (its input count in round 1, else 0).
    coins: u32,
    fee: u64,
    pub(super) state: S,
    /// The run's transactions whose output this one spends (none in round
    /// 1), as indices into the run.
    parents: Vec<usize>,
    /// When its broadcast went out (`Sent`), or when a reorg returned it to
    /// pending: the 30 minutes count from here.
    sent_at: Option<i64>,
    /// Failed broadcasts (not rejections) so far.
    failures: u8,
    /// After a failed broadcast: not again before this time.
    retry_at: Option<i64>,
    /// P6-X61 (X53-d1 N1): a broadcast of it may have reached the network —
    /// a refusal that left its record in place (the caution text), or a
    /// refusal on a retry — so its coins are never reported unchanged.
    doubt: bool,
}

impl RunTx {
    /// A transaction signed at confirm, `Queued`.
    pub(super) fn new(
        round: u32,
        raw: RawTx,
        txid: Txid,
        inputs: Vec<OutPoint>,
        coins: u32,
        fee: u64,
    ) -> Self {
        Self {
            round,
            raw,
            txid,
            inputs,
            coins,
            fee,
            state: S::Queued,
            parents: Vec::new(),
            sent_at: None,
            failures: 0,
            retry_at: None,
            doubt: false,
        }
    }
}

/// A confirmed run: its signed transactions in plan order (round by round)
/// and where each one stands.
pub(super) struct RunState {
    pub(super) id: RunId,
    rounds: u32,
    pub(super) txs: Vec<RunTx>,
    pub(super) end: Option<ConsolidationEnd>,
    last_reason: Option<String>,
    fee_too_low: bool,
    /// The transaction being broadcast (the runtime lock is released
    /// meanwhile); it stays `Queued`, so its coins stay reserved.
    in_flight: Option<usize>,
    /// Stop arrived; the end is `Stopped` once nothing is in flight.
    stopped: bool,
    /// The next block's estimate, while waiting for a block.
    eta: Option<i64>,
    last_broadcast: Option<i64>,
    /// The tip height last seen, and when it last changed.
    tip: Option<u32>,
    last_tip_at: Option<i64>,
    /// The progress last emitted (an event goes out on every change).
    emitted: Option<ConsolidationProgress>,
}

impl RunState {
    /// A run of `rounds` rounds over `txs`, every one `Queued`. A
    /// transaction's parents are the run's transactions it spends from.
    pub(super) fn new(id: RunId, rounds: u32, mut txs: Vec<RunTx>) -> Self {
        let index: HashMap<Txid, usize> =
            txs.iter().enumerate().map(|(i, t)| (t.txid, i)).collect();
        for t in &mut txs {
            let mut parents: Vec<usize> = t
                .inputs
                .iter()
                .filter_map(|op| index.get(&op.txid).copied())
                .collect();
            parents.sort_unstable();
            parents.dedup();
            t.parents = parents;
        }
        Self {
            id,
            rounds,
            txs,
            end: None,
            last_reason: None,
            fee_too_low: false,
            in_flight: None,
            stopped: false,
            eta: None,
            last_broadcast: None,
            tip: None,
            last_tip_at: None,
            emitted: None,
        }
    }

    /// Whether any transaction spends another one of this run (a later
    /// round). P6-X44: `install` refuses such a run.
    pub(super) fn has_dependants(&self) -> bool {
        self.txs.iter().any(|t| !t.parents.is_empty())
    }

    /// The tip height as the loop sees it now: a change is a new tip (the
    /// first call only notes it).
    pub(super) fn note_tip(&mut self, height: u32, now: i64) {
        if self.tip.is_some_and(|h| h != height) {
            self.last_tip_at = Some(now);
        }
        self.tip = Some(height);
    }

    /// The next thing to do (spec §3.2, the rules in order). `status` is
    /// the ledger's view of a transaction (`None`: unknown, or not
    /// readable now).
    pub(super) fn step(
        &mut self,
        now: i64,
        status: &dyn Fn(&Txid) -> Option<LedgerStatus>,
    ) -> Step {
        if self.end.is_some() {
            return Step::Done;
        }
        if self.in_flight.is_some() {
            // The loop records the broadcast before it steps again.
            return Step::Wait;
        }
        if self.stopped {
            return self.finish();
        }
        let n = self.txs.len();
        // 1. In a block ⇒ `Confirmed`. A parent a reorg returns to pending
        //    is not ready again (and its 30 minutes start over); an
        //    InstantSend lock is not a block. A conflicted or dropped one
        //    fails its dependants (rule 3).
        let mut lost = vec![false; n];
        for (i, t) in self.txs.iter_mut().enumerate() {
            if !matches!(t.state, S::Sent | S::Confirmed) {
                continue;
            }
            match status(&t.txid) {
                Some(LedgerStatus::Confirmed | LedgerStatus::Final) => t.state = S::Confirmed,
                Some(LedgerStatus::Pending | LedgerStatus::Unverified | LedgerStatus::Instant)
                    if t.state == S::Confirmed =>
                {
                    t.state = S::Sent;
                    t.sent_at = Some(now);
                }
                Some(LedgerStatus::Conflicted | LedgerStatus::Dropped) => {
                    if t.state == S::Confirmed {
                        t.state = S::Sent;
                    }
                    lost[i] = true;
                }
                _ => {}
            }
        }
        // 2. Sent more than 30 minutes ago ⇒ `TimedOut`.
        for t in &mut self.txs {
            if t.state == S::Sent
                && t.sent_at
                    .is_some_and(|at| now.saturating_sub(at) > TIMEOUT_SECS)
            {
                t.state = S::TimedOut;
            }
        }
        // 3. A parent that will never confirm ⇒ `NotSent`, cascading (plan
        //    order puts parents first). Only dependants are dropped.
        for i in 0..n {
            if self.txs[i].state != S::Queued {
                continue;
            }
            let dead = self.txs[i].parents.iter().any(|&p| {
                lost[p] || matches!(self.txs[p].state, S::NotAccepted | S::NotSent | S::TimedOut)
            });
            if dead {
                self.txs[i].state = S::NotSent;
            }
        }
        // 4. The next `Queued` transaction whose parents are all in a block
        //    (round 1 has none): one at a time, in plan order.
        let ready = (0..n).find(|&i| {
            let t = &self.txs[i];
            t.state == S::Queued
                && t.retry_at.is_none_or(|at| now >= at)
                && t.parents.iter().all(|&p| self.txs[p].state == S::Confirmed)
        });
        if let Some(i) = ready {
            self.in_flight = Some(i);
            self.eta = None;
            return Step::Broadcast(i);
        }
        // 5. A sent transaction has a `Queued` dependant ⇒ wait for a block.
        let for_block = self.txs.iter().any(|t| {
            t.state == S::Queued && t.parents.iter().any(|&p| self.txs[p].state == S::Sent)
        });
        if for_block {
            self.eta = self
                .last_broadcast
                .max(self.last_tip_at)
                .map(|t| t + BLOCK_SECS);
            return Step::Wait;
        }
        self.eta = None;
        // A retry is due later (its own, or a parent's).
        let for_retry = self.txs.iter().any(|t| {
            t.state == S::Queued
                && (t.retry_at.is_some_and(|at| at > now)
                    || t.parents.iter().any(|&p| self.txs[p].state == S::Queued))
        });
        if for_retry {
            return Step::Wait;
        }
        // 6. Done: a one-round run ends after its last broadcast.
        self.finish()
    }

    /// End the run: nothing is left `Queued` (a guard: the rules leave
    /// nothing), and the end follows from what was sent.
    fn finish(&mut self) -> Step {
        for t in &mut self.txs {
            if t.state == S::Queued {
                t.state = S::NotSent;
            }
        }
        self.eta = None;
        let sent = self.count(is_sent);
        self.end = Some(if self.stopped {
            ConsolidationEnd::Stopped
        } else if sent == n32(self.txs.len()) {
            ConsolidationEnd::Completed
        } else if sent == 0 {
            ConsolidationEnd::Failed
        } else {
            ConsolidationEnd::Partial
        });
        Step::Done
    }

    /// The outcome of transaction `i`'s broadcast. `Ok` ⇒ `Sent` (finding
    /// 040's accepted and unconfirmed outcomes both: the wired broadcaster
    /// registered it as own). A node's rejection ⇒ `NotAccepted`; it does
    /// not stop the round. A rejection for its fee also sets `fee_too_low`
    /// (P6-X06, finding 101: the Priority offer at the run's end). Any
    /// other error is tried again twice, 5 s apart, then `NotSent` (at once
    /// after a Stop).
    ///
    /// P6-X61 (X53-d1 N1): a rejection on a retry (an earlier attempt
    /// failed) ⇒ `NotSent`, never "not accepted, inputs unchanged": the
    /// earlier attempt may have reached the network (the broadcaster kept
    /// its record and said so: the caution text), and the retry found that
    /// record and was refused. The reason is the caution text, and its
    /// coins are not counted unchanged; nor are those of a transaction
    /// whose refusal came with the caution text. A caution stays the run's
    /// reason over a later plain one ([`Self::note_reason`]).
    pub(super) fn record(&mut self, i: usize, result: Result<Txid, CoreError>, now: i64) {
        if self.in_flight == Some(i) {
            self.in_flight = None;
        }
        let stopped = self.stopped;
        let mut reason = None;
        if let Some(t) = self.txs.get_mut(i).filter(|t| t.state == S::Queued) {
            match result {
                Ok(_) => {
                    t.state = S::Sent;
                    t.sent_at = Some(now);
                    t.retry_at = None;
                    self.last_broadcast = Some(now);
                }
                Err(CoreError::BroadcastRejected { reason: r, .. }) if t.failures > 0 => {
                    // P6-X61 (X53-d1 N1): the send may still go through,
                    // so no fee offer either.
                    t.state = S::NotSent;
                    t.retry_at = None;
                    t.doubt = true;
                    reason = Some(if is_caution(&r) { r } else { caution(&r) });
                }
                Err(CoreError::BroadcastRejected { reason: r, fee }) => {
                    // P6-X06 (finding 101): the broadcaster reports every
                    // peer reject as `BroadcastRejected` (nothing builds
                    // `CoreError::FeeTooLow`); P6-X83: the fee refusal is its
                    // typed `fee` flag (wire code 0x42), as the plain send
                    // reads it (V06).
                    t.state = S::NotAccepted;
                    self.fee_too_low |= fee;
                    reason = Some(r);
                }
                Err(e) => {
                    let text = e.to_string();
                    t.doubt |= is_caution(&text);
                    t.failures = t.failures.saturating_add(1);
                    if stopped || t.failures > RETRIES {
                        t.state = S::NotSent;
                        t.retry_at = None;
                    } else {
                        t.retry_at = Some(now.saturating_add(RETRY_SECS));
                    }
                    reason = Some(text);
                }
            }
        }
        if let Some(r) = reason {
            self.note_reason(r);
        }
        if self.stopped && self.in_flight.is_none() && self.end.is_none() {
            self.finish();
        }
    }

    /// The run's last reason is now `reason`, except that a caution (the
    /// send may still go through: check Activity) is not replaced by a
    /// later plain reason, so the end never loses it (P6-X61).
    fn note_reason(&mut self, reason: String) {
        if self.last_reason.as_deref().is_some_and(is_caution) && !is_caution(&reason) {
            return;
        }
        self.last_reason = Some(reason);
    }

    /// Stop: every `Queued` transaction becomes `NotSent`, except the one
    /// in flight (its broadcast finishes and is recorded); the end is
    /// `Stopped`. Returns whether anything changed.
    pub(super) fn stop(&mut self) -> bool {
        if self.end.is_some() || self.stopped {
            return false;
        }
        self.stopped = true;
        let flying = self.in_flight;
        for (i, t) in self.txs.iter_mut().enumerate() {
            if t.state == S::Queued && flying != Some(i) {
                t.state = S::NotSent;
            }
        }
        if flying.is_none() {
            self.finish();
        }
        true
    }

    /// The thread could not run: nothing more is sent.
    pub(super) fn give_up(&mut self, reason: String) {
        if self.end.is_none() {
            self.last_reason = Some(reason);
            self.finish();
        }
    }

    /// The coins no draft may take: the inputs of every `Queued`
    /// transaction (the one in flight included). A sent transaction's
    /// inputs pass to the ledger's own hold.
    pub(super) fn reserved(&self) -> impl Iterator<Item = OutPoint> + '_ {
        self.txs
            .iter()
            .filter(|t| t.state == S::Queued)
            .flat_map(|t| t.inputs.iter().copied())
    }

    /// Whether a step needs the ledger (something is sent).
    fn watching(&self) -> bool {
        self.txs
            .iter()
            .any(|t| matches!(t.state, S::Sent | S::Confirmed))
    }

    /// How long the loop may wait before the next step: at most
    /// [`POLL_SECS`], less when a retry is due sooner.
    pub(super) fn wait_secs(&self, now: i64) -> i64 {
        self.txs
            .iter()
            .filter(|t| t.state == S::Queued)
            .filter_map(|t| t.retry_at)
            .map(|at| at.saturating_sub(now))
            .fold(POLL_SECS, i64::min)
            .max(0)
    }

    fn count(&self, f: impl Fn(S) -> bool) -> u32 {
        n32(self.txs.iter().filter(|t| f(t.state)).count())
    }

    pub(super) fn progress(&self) -> ConsolidationProgress {
        let unsent = |s: S| matches!(s, S::NotAccepted | S::NotSent);
        let coins = |f: &dyn Fn(S) -> bool| -> u32 {
            self.txs
                .iter()
                .filter(|t| f(t.state))
                .fold(0u32, |a, t| a.saturating_add(t.coins))
        };
        // P6-X61 (X53-d1 N1): a transaction that may have reached the
        // network does not leave its coins unchanged as far as the run can
        // tell (the caution text says to check Activity).
        let unchanged = self
            .txs
            .iter()
            .filter(|t| unsent(t.state) && !t.doubt)
            .fold(0u32, |a, t| a.saturating_add(t.coins));
        let round = self
            .txs
            .iter()
            .find(|t| matches!(t.state, S::Queued | S::Sent))
            .map_or(self.rounds, |t| t.round);
        ConsolidationProgress {
            run: self.id,
            round,
            rounds: self.rounds,
            total: n32(self.txs.len()),
            sent: self.count(is_sent),
            confirmed: self.count(|s| s == S::Confirmed),
            not_accepted: self.count(|s| s == S::NotAccepted),
            not_sent: self.count(|s| s == S::NotSent),
            coins_combined: coins(&is_sent),
            coins_unchanged: unchanged,
            next_block_eta_unix: self.eta,
            end: self.end,
            fee_too_low: self.fee_too_low,
        }
    }

    /// The progress, when it changed since it was last taken (the caller
    /// emits it).
    pub(super) fn take_change(&mut self) -> Option<ConsolidationProgress> {
        let p = self.progress();
        if self.emitted == Some(p) {
            return None;
        }
        self.emitted = Some(p);
        Some(p)
    }

    pub(super) fn status(&self) -> ConsolidationStatus {
        ConsolidationStatus {
            progress: self.progress(),
            txs: self
                .txs
                .iter()
                .map(|t| ConsolidationTx {
                    round: t.round,
                    txid: t.txid,
                    inputs: n32(t.inputs.len()),
                    fee_sats: t.fee,
                    state: t.state,
                })
                .collect(),
            last_reason: self.last_reason.clone(),
        }
    }
}

/// Sent, whatever came after (the coins it spends are combined).
fn is_sent(s: S) -> bool {
    matches!(s, S::Sent | S::Confirmed | S::TimedOut)
}

/// A reason that ends with the caution sentence: the send may still go
/// through (the broadcaster's text for a refusal that kept its record,
/// P6-X53 T1).
fn is_caution(reason: &str) -> bool {
    reason
        .strip_suffix('.')
        .is_some_and(|r| r.ends_with(crate::broadcast::MAY_STILL_GO_THROUGH))
}

/// The caution text for a refusal on a retry, from the broadcaster's own
/// two approved sentences (P6-X53 T1): "Two network peers refused the send
/// ({reason}). This payment may still go through; check Activity before
/// sending again."
fn caution(reason: &str) -> String {
    format!(
        "{} ({reason}). {}.",
        crate::broadcast::REFUSED_BY_TWO_PEERS,
        crate::broadcast::MAY_STILL_GO_THROUGH
    )
}

// ---------------------------------------------------------------------------
// the thread

/// What one turn of the loop sees under the runtime lock.
pub(super) struct Host<'a> {
    /// The generation of the Core in the slot.
    pub(super) generation: u64,
    pub(super) slot: &'a mut ConsolidationSlot,
    /// The ledger's view of a transaction.
    pub(super) status: &'a dyn Fn(&Txid) -> Option<LedgerStatus>,
    pub(super) tip: u32,
    pub(super) broadcaster: Option<Arc<dyn Broadcaster>>,
    pub(super) emit: &'a mut dyn FnMut(ConsolidationProgress),
}

/// The world the loop runs in: the runtime slot, the network, the clock
/// ([`Live`]; the tests script one).
pub(super) trait World {
    /// `f` under the runtime lock; `None` when no runtime is in the slot.
    fn locked<R>(&mut self, f: impl FnOnce(Host<'_>) -> R) -> Option<R>;
    /// Broadcast `tx` (the runtime lock is not held).
    fn broadcast(&mut self, b: &dyn Broadcaster, tx: &RawTx) -> Result<Txid, CoreError>;
    /// Wait up to `secs` seconds; an event may end the wait early.
    fn wait(&mut self, secs: i64);
    /// Unix seconds.
    fn now(&mut self) -> i64;
}

/// One turn's decision, carried out with the lock released.
enum Turn {
    Send(usize, RawTx, Option<Arc<dyn Broadcaster>>),
    Wait(i64),
    Done,
}

/// The run this thread drives, while the slot still holds it: the same
/// Core generation and the same run id. Otherwise the thread is stale.
fn this_run(
    generation: u64,
    slot: &mut ConsolidationSlot,
    want_generation: u64,
    run: RunId,
) -> Option<&mut RunState> {
    if generation != want_generation {
        return None;
    }
    slot.run.as_mut().filter(|r| r.id == run)
}

/// The text a run keeps when its thread panicked.
const THREAD_PANICKED: &str = "sending stopped after an internal error";

/// Run the loop ([`drive_loop`]). If it panics (the broadcaster, the
/// ledger read), the run ends here: nothing more is sent, so nothing stays
/// `Queued` and no coin stays reserved (P6-V24b-R). Without this the slot
/// would read "already running" until the Core restarts.
pub(super) fn drive(world: &mut impl World, run: RunId, generation: u64) {
    let looped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drive_loop(world, run, generation);
    }));
    if looped.is_err() {
        world.locked(|h| {
            if let Some(r) = this_run(h.generation, h.slot, generation, run) {
                r.give_up(THREAD_PANICKED.into());
                if let Some(p) = r.take_change() {
                    (h.emit)(p);
                }
            }
        });
    }
}

/// The loop: lock, step, unlock; broadcast; lock, record, emit. It ends
/// when the run ends, the runtime is gone, or the Core's generation is no
/// longer `generation` (silently: a stale thread touches nothing).
fn drive_loop(world: &mut impl World, run: RunId, generation: u64) {
    loop {
        let now = world.now();
        let turn = world.locked(|h| {
            let Host {
                generation: g,
                slot,
                status,
                tip,
                broadcaster,
                emit,
            } = h;
            let r = this_run(g, slot, generation, run)?;
            r.note_tip(tip, now);
            let step = r.step(now, status);
            if let Some(p) = r.take_change() {
                emit(p);
            }
            Some(match step {
                Step::Broadcast(i) => Turn::Send(i, r.txs[i].raw.clone(), broadcaster),
                Step::Wait => Turn::Wait(r.wait_secs(now)),
                Step::Done => Turn::Done,
            })
        });
        match turn.flatten() {
            None | Some(Turn::Done) => return,
            Some(Turn::Wait(secs)) => world.wait(secs),
            Some(Turn::Send(i, tx, b)) => {
                let result = match b {
                    Some(b) => world.broadcast(&*b, &tx),
                    None => Err(CoreError::Other(NO_BROADCASTER.into())),
                };
                let now = world.now();
                let recorded = world.locked(|h| {
                    let Host {
                        generation: g,
                        slot,
                        emit,
                        ..
                    } = h;
                    let r = this_run(g, slot, generation, run)?;
                    r.record(i, result, now);
                    if let Some(p) = r.take_change() {
                        emit(p);
                    }
                    Some(())
                });
                if recorded.flatten().is_none() {
                    return;
                }
            }
        }
    }
}

/// The real world: the process-wide runtime slot, the wired broadcaster on
/// a current-thread tokio runtime, the event bus.
struct Live {
    tokio: tokio::runtime::Runtime,
    events: Receiver<Event>,
    /// The bus is gone (the runtime shut down): waits just sleep.
    closed: bool,
}

impl World for Live {
    fn locked<R>(&mut self, f: impl FnOnce(Host<'_>) -> R) -> Option<R> {
        crate::core::with_runtime(|rt| {
            // One read handle per turn, and only when something was sent.
            let ledger = if rt
                .consolidation
                .run
                .as_ref()
                .is_some_and(RunState::watching)
            {
                crate::queries::open_ledger(rt).ok()
            } else {
                None
            };
            let status = |txid: &Txid| {
                ledger
                    .as_ref()
                    .and_then(|l| l.status_of(txid).ok().flatten())
            };
            let tip = rt.events.snapshot().tip_height;
            let broadcaster = crate::send::broadcaster_of(rt);
            let events = &rt.events;
            let mut emit = |p| events.emit(Event::Consolidation(p));
            Ok(f(Host {
                generation: crate::core::generation(),
                slot: &mut rt.consolidation,
                status: &status,
                tip,
                broadcaster,
                emit: &mut emit,
            }))
        })
        .ok()
    }

    fn broadcast(&mut self, b: &dyn Broadcaster, tx: &RawTx) -> Result<Txid, CoreError> {
        self.tokio.block_on(b.broadcast(tx))
    }

    fn wait(&mut self, secs: i64) {
        let until = Instant::now() + Duration::from_secs(u64::try_from(secs).unwrap_or(0));
        loop {
            while !self.closed {
                match self.events.try_recv() {
                    Ok(Event::Tip { .. } | Event::TxChanged(_) | Event::Consolidation(_))
                    | Err(TryRecvError::Lagged(_)) => return,
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => {
                        // The next turn finds the runtime gone.
                        self.closed = true;
                        return;
                    }
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(WAIT_SLICE));
        }
    }

    fn now(&mut self) -> i64 {
        crate::send::now_unix_secs()
    }
}

/// Start the thread that sends run `run` (under the runtime lock, right
/// after the run is installed: every round is signed by then).
pub(super) fn spawn(rt: &mut CoreRuntime, run: RunId) {
    let generation = crate::core::generation();
    let events = rt.events.subscribe();
    let started = std::thread::Builder::new()
        .name(format!("rl-consolidate-{}", run.0))
        .spawn(move || {
            // The own-broadcast write checks this (`spv_register_own`): a
            // broadcast that returns after a restart writes nothing into the
            // next Core's wallet. A restart before this line ends the
            // thread at its first turn (`this_run`), before any broadcast.
            crate::spv::set_thread_generation();
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(tokio) => drive(
                    &mut Live {
                        tokio,
                        events,
                        closed: false,
                    },
                    run,
                    generation,
                ),
                Err(e) => {
                    let _ = crate::core::with_runtime(|rt| {
                        if crate::core::generation() == generation {
                            give_up(rt, run, format!("could not start sending: {e}"));
                        }
                        Ok(())
                    });
                }
            }
        });
    if let Err(e) = started {
        give_up(rt, run, format!("could not start sending: {e}"));
    }
}

/// End run `run` without sending more, and emit.
fn give_up(rt: &mut CoreRuntime, run: RunId, reason: String) {
    if let Some(r) = rt.consolidation.run.as_mut().filter(|r| r.id == run) {
        r.give_up(reason);
        if let Some(p) = r.take_change() {
            rt.events.emit(Event::Consolidation(p));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::{TxIn, TxOut};

    use super::super::SigningHold;
    use super::*;

    const T0: i64 = 1_800_000_000;

    /// Round 1: `round1` transactions of two fresh coins each. Later round:
    /// one transaction per entry, spending output 0 of the round-1
    /// transactions it names.
    fn build(round1: usize, round2: &[&[usize]]) -> RunState {
        let raw = |inputs: Vec<OutPoint>, tag: u8| RawTx {
            version: 1,
            tx_type: 0,
            inputs: inputs
                .into_iter()
                .map(|prev_out| TxIn {
                    prev_out,
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                })
                .collect(),
            outputs: vec![TxOut {
                value: 1_000,
                script: vec![tag],
            }],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let mut txs: Vec<RunTx> = Vec::new();
        for i in 0..round1 {
            let coin = |k: usize| OutPoint {
                txid: Hash256::of(b"a wallet coin"),
                vout: u32::try_from(2 * i + k).unwrap(),
            };
            let inputs = vec![coin(0), coin(1)];
            let tx = raw(inputs.clone(), 1);
            txs.push(RunTx::new(1, tx.clone(), tx.txid(), inputs, 2, 100));
        }
        for parents in round2 {
            let inputs: Vec<OutPoint> = parents
                .iter()
                .map(|&p| OutPoint {
                    txid: txs[p].txid,
                    vout: 0,
                })
                .collect();
            let tx = raw(inputs.clone(), 2);
            txs.push(RunTx::new(2, tx.clone(), tx.txid(), inputs, 0, 100));
        }
        let rounds = if round2.is_empty() { 1 } else { 2 };
        RunState::new(RunId(1), rounds, txs)
    }

    fn none(_: &Txid) -> Option<LedgerStatus> {
        None
    }

    fn by(m: &HashMap<Txid, LedgerStatus>) -> impl Fn(&Txid) -> Option<LedgerStatus> + '_ {
        move |t| m.get(t).copied()
    }

    fn states(r: &RunState) -> Vec<S> {
        r.txs.iter().map(|t| t.state).collect()
    }

    /// Step and broadcast (each one accepted) until the run waits or ends.
    fn flush(
        r: &mut RunState,
        now: i64,
        status: &dyn Fn(&Txid) -> Option<LedgerStatus>,
    ) -> (Vec<usize>, Step) {
        let mut sent = Vec::new();
        loop {
            match r.step(now, status) {
                Step::Broadcast(i) => {
                    r.record(i, Ok(r.txs[i].txid), now);
                    sent.push(i);
                }
                other => return (sent, other),
            }
        }
    }

    /// Spec §3.2 rules 1 and 4: round 2 waits until EVERY parent is in a
    /// block (an InstantSend lock is not a block) and goes out on the next
    /// step after the last one confirms.
    #[test]
    fn round_two_waits_for_every_parent_then_goes_on_the_next_step() {
        let mut r = build(3, &[&[0, 1, 2]]);
        let (sent, step) = flush(&mut r, T0, &none);
        assert_eq!((sent, step), (vec![0, 1, 2], Step::Wait));
        let id: Vec<Txid> = r.txs.iter().map(|t| t.txid).collect();
        let mut m = HashMap::from([
            (id[0], LedgerStatus::Confirmed),
            (id[1], LedgerStatus::Final),
            (id[2], LedgerStatus::Pending),
        ]);
        assert_eq!(
            r.step(T0 + 60, &by(&m)),
            Step::Wait,
            "two of three parents in a block"
        );
        m.insert(id[2], LedgerStatus::Instant);
        assert_eq!(
            r.step(T0 + 61, &by(&m)),
            Step::Wait,
            "an InstantSend lock is not a block"
        );
        assert_eq!(states(&r), [S::Confirmed, S::Confirmed, S::Sent, S::Queued]);
        m.insert(id[2], LedgerStatus::Confirmed);
        assert_eq!(
            r.step(T0 + 62, &by(&m)),
            Step::Broadcast(3),
            "the step after the last parent confirms"
        );
    }

    /// Rule 1: a parent a reorg returns to pending makes its dependants
    /// not ready, until it is in a block again.
    #[test]
    fn a_reorg_back_to_pending_does_not_make_dependants_ready() {
        let mut r = build(2, &[&[0, 1]]);
        flush(&mut r, T0, &none);
        let (a, b) = (r.txs[0].txid, r.txs[1].txid);
        let mut m = HashMap::from([(a, LedgerStatus::Confirmed), (b, LedgerStatus::Pending)]);
        assert_eq!(r.step(T0 + 100, &by(&m)), Step::Wait);
        assert_eq!(r.txs[0].state, S::Confirmed);
        // The block with A is replaced; B lands in the new one.
        m.insert(a, LedgerStatus::Pending);
        m.insert(b, LedgerStatus::Confirmed);
        assert_eq!(r.step(T0 + 200, &by(&m)), Step::Wait, "A is pending again");
        assert_eq!(r.txs[0].state, S::Sent);
        // Its 30 minutes start over at the reorg.
        assert_eq!(r.step(T0 + 200 + TIMEOUT_SECS, &by(&m)), Step::Wait);
        m.insert(a, LedgerStatus::Confirmed);
        assert_eq!(r.step(T0 + 300 + TIMEOUT_SECS, &by(&m)), Step::Broadcast(2));
    }

    /// Rule 5: `next_block_eta_unix` is the later of the last broadcast and
    /// the last new tip, plus 120 s; none before the wait starts.
    #[test]
    fn the_eta_is_set_when_the_wait_starts_and_after_a_tip() {
        let mut r = build(2, &[&[0, 1]]);
        r.note_tip(500, T0);
        assert_eq!(r.progress().next_block_eta_unix, None);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        assert_eq!(r.progress().next_block_eta_unix, None);
        r.record(0, Ok(r.txs[0].txid), T0);
        assert_eq!(r.step(T0 + 3, &none), Step::Broadcast(1));
        r.record(1, Ok(r.txs[1].txid), T0 + 3);
        assert_eq!(r.step(T0 + 4, &none), Step::Wait);
        assert_eq!(
            r.progress().next_block_eta_unix,
            Some(T0 + 3 + BLOCK_SECS),
            "at start"
        );
        r.note_tip(500, T0 + 50);
        r.step(T0 + 50, &none);
        assert_eq!(
            r.progress().next_block_eta_unix,
            Some(T0 + 3 + BLOCK_SECS),
            "same tip"
        );
        // A block with one of the two parents.
        r.note_tip(501, T0 + 60);
        let m = HashMap::from([(r.txs[0].txid, LedgerStatus::Confirmed)]);
        assert_eq!(r.step(T0 + 60, &by(&m)), Step::Wait);
        assert_eq!(
            r.progress().next_block_eta_unix,
            Some(T0 + 60 + BLOCK_SECS),
            "after a tip"
        );
    }

    /// Rule 3 and `record`: a rejected round-1 transaction drops only its
    /// dependants; the round goes on (2 of 3 sent) and an independent
    /// round-2 transaction still goes out.
    #[test]
    fn a_rejected_round_one_tx_drops_only_its_dependants() {
        let mut r = build(3, &[&[0, 1], &[2]]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        r.record(
            0,
            Err(CoreError::BroadcastRejected {
                reason: "bad-txns-in-belowout".into(),
                fee: false,
            }),
            T0,
        );
        let (sent, step) = flush(&mut r, T0, &none);
        assert_eq!(
            (sent, step),
            (vec![1, 2], Step::Wait),
            "a rejection does not stop the round"
        );
        assert_eq!(
            states(&r),
            [S::NotAccepted, S::Sent, S::Sent, S::NotSent, S::Queued]
        );
        let m = HashMap::from([
            (r.txs[1].txid, LedgerStatus::Confirmed),
            (r.txs[2].txid, LedgerStatus::Confirmed),
        ]);
        let (sent, step) = flush(&mut r, T0 + 120, &by(&m));
        assert_eq!((sent, step), (vec![4], Step::Done));
        let p = r.progress();
        assert_eq!(p.end, Some(ConsolidationEnd::Partial));
        assert_eq!((p.sent, p.not_accepted, p.not_sent), (3, 1, 1));
        assert_eq!((p.coins_combined, p.coins_unchanged), (4, 2));
        assert_eq!(
            r.status().last_reason.as_deref(),
            Some("bad-txns-in-belowout")
        );
        assert!(!p.fee_too_low);
    }

    /// P6-X06 (finding 101): a node's refusal for the fee (its typed `fee`
    /// flag since P6-X83, wire code 0x42) sets `fee_too_low`, the flag
    /// behind "Plan again at Priority" and the CLI's hint. A later refusal
    /// for another reason does not clear it; neither stops the round.
    #[test]
    fn a_fee_refusal_sets_fee_too_low_and_the_round_goes_on() {
        let mut r = build(3, &[&[0, 1], &[2]]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        r.record(
            0,
            Err(CoreError::BroadcastRejected {
                reason: "tx: min relay fee not met".into(),
                fee: true,
            }),
            T0,
        );
        assert!(r.progress().fee_too_low, "a fee refusal offers Priority");
        assert_eq!(r.step(T0, &none), Step::Broadcast(1));
        r.record(
            1,
            Err(CoreError::BroadcastRejected {
                reason: "tx: bad-txns-in-belowout".into(),
                fee: false,
            }),
            T0,
        );
        assert!(r.progress().fee_too_low, "a later refusal keeps it");
        let (sent, step) = flush(&mut r, T0, &none);
        assert_eq!(
            (sent, step),
            (vec![2], Step::Wait),
            "a rejection does not stop the round"
        );
        let m = HashMap::from([(r.txs[2].txid, LedgerStatus::Confirmed)]);
        let (sent, step) = flush(&mut r, T0 + 120, &by(&m));
        assert_eq!((sent, step), (vec![4], Step::Done));
        let p = r.progress();
        assert_eq!(p.end, Some(ConsolidationEnd::Partial));
        assert_eq!((p.sent, p.not_accepted, p.not_sent), (2, 2, 1));
        assert!(p.fee_too_low, "the ended run offers Priority");
        assert_eq!(
            r.status().last_reason.as_deref(),
            Some("tx: bad-txns-in-belowout")
        );
    }

    /// Rule 2: a transaction sent MORE than 30 minutes ago and in no block
    /// is `TimedOut`; its dependants are dropped.
    #[test]
    fn a_tx_unconfirmed_for_thirty_minutes_times_out() {
        let mut r = build(1, &[&[0]]);
        flush(&mut r, T0, &none);
        let m = HashMap::from([(r.txs[0].txid, LedgerStatus::Pending)]);
        assert_eq!(
            r.step(T0 + TIMEOUT_SECS, &by(&m)),
            Step::Wait,
            "30 minutes is not more"
        );
        assert_eq!(r.txs[0].state, S::Sent);
        assert_eq!(r.step(T0 + TIMEOUT_SECS + 1, &by(&m)), Step::Done);
        assert_eq!(states(&r), [S::TimedOut, S::NotSent]);
        assert_eq!(r.progress().end, Some(ConsolidationEnd::Partial));
    }

    /// Rule 3 (P6-V24b-R): a sent parent the ledger calls Conflicted (or
    /// Dropped) will never confirm, so its dependant is dropped at once,
    /// not after the 30 minutes. Only its dependant: the other chain goes on.
    #[test]
    fn a_conflicted_parent_drops_only_its_dependants() {
        let mut r = build(2, &[&[0], &[1]]);
        assert_eq!(flush(&mut r, T0, &none), (vec![0, 1], Step::Wait));
        let m = HashMap::from([
            (r.txs[0].txid, LedgerStatus::Conflicted),
            (r.txs[1].txid, LedgerStatus::Confirmed),
        ]);
        assert_eq!(flush(&mut r, T0 + 120, &by(&m)), (vec![3], Step::Done));
        assert_eq!(states(&r), [S::Sent, S::Confirmed, S::NotSent, S::Sent]);
        assert_eq!(r.progress().end, Some(ConsolidationEnd::Partial));
        assert_eq!(r.reserved().count(), 0);
    }

    /// Spec §3.3: Stop between rounds drops the unsent round and ends the
    /// run; sent ones stay sent. A Stop during a broadcast lets it finish.
    #[test]
    fn stop_between_rounds_and_during_a_broadcast() {
        let mut r = build(3, &[&[0, 1, 2]]);
        flush(&mut r, T0, &none);
        assert!(r.stop());
        assert!(!r.stop(), "idempotent");
        assert_eq!(states(&r), [S::Sent, S::Sent, S::Sent, S::NotSent]);
        assert_eq!(r.progress().end, Some(ConsolidationEnd::Stopped));
        assert_eq!(r.step(T0 + 1, &none), Step::Done);
        assert_eq!(r.reserved().count(), 0);

        let mut r = build(2, &[]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        assert!(r.stop());
        assert_eq!(
            states(&r),
            [S::Queued, S::NotSent],
            "the broadcast in flight finishes"
        );
        assert_eq!(r.progress().end, None);
        assert_eq!(
            r.reserved().count(),
            2,
            "its coins stay reserved until then"
        );
        r.record(0, Ok(r.txs[0].txid), T0 + 1);
        assert_eq!(states(&r), [S::Sent, S::NotSent]);
        assert_eq!(r.progress().end, Some(ConsolidationEnd::Stopped));
    }

    /// `record`: a transport error is tried again twice, 5 s apart, then
    /// the transaction is `NotSent`.
    #[test]
    fn a_transport_error_is_retried_twice_five_seconds_apart() {
        let mut r = build(1, &[]);
        let mut tries = Vec::new();
        let mut now = T0;
        loop {
            match r.step(now, &none) {
                Step::Broadcast(0) => {
                    tries.push(now);
                    r.record(0, Err(CoreError::Io("connection reset".into())), now);
                }
                Step::Wait => {
                    assert_eq!(r.txs[0].state, S::Queued);
                    assert!((1..=RETRY_SECS).contains(&r.wait_secs(now)));
                    now += 1;
                }
                Step::Done => break,
                Step::Broadcast(i) => panic!("unexpected broadcast {i}"),
            }
        }
        assert_eq!(tries, [T0, T0 + 5, T0 + 10]);
        assert_eq!(r.txs[0].state, S::NotSent);
        assert_eq!(r.progress().end, Some(ConsolidationEnd::Failed));
        assert!(r.status().last_reason.unwrap().contains("connection reset"));
    }

    /// The broadcaster's text for a refusal that kept the record (P6-X53
    /// T1): the send may still go through.
    fn kept(reason: &str) -> CoreError {
        CoreError::Other(caution(reason))
    }

    /// P6-X61 (X53-d1 N1): the first attempt was refused but the record
    /// stayed (the caution text: tried again); the retry finds the record
    /// and two peers refuse it. Not sent — never "not accepted, inputs
    /// unchanged" — the reason is the caution text around the retry's
    /// refusal, and its two coins are not counted unchanged. Red before the fix: `NotAccepted`, 2 coins
    /// unchanged, the retry's bare reason.
    #[test]
    fn a_refusal_on_a_retry_is_not_sent_with_the_caution() {
        let mut r = build(2, &[]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        r.record(0, Err(kept("txn-mempool-conflict")), T0);
        assert_eq!(r.txs[0].state, S::Queued, "tried again");
        assert_eq!(r.step(T0, &none), Step::Broadcast(1));
        r.record(1, Ok(r.txs[1].txid), T0);
        assert_eq!(r.step(T0 + 1, &none), Step::Wait, "the retry is not due");
        assert_eq!(r.step(T0 + RETRY_SECS, &none), Step::Broadcast(0));
        r.record(
            0,
            Err(CoreError::BroadcastRejected {
                reason: "tx: txn-already-known".into(),
                fee: false,
            }),
            T0 + RETRY_SECS,
        );
        assert_eq!(states(&r), [S::NotSent, S::Sent]);
        assert_eq!(r.step(T0 + RETRY_SECS, &none), Step::Done);
        let p = r.progress();
        assert_eq!(p.end, Some(ConsolidationEnd::Partial));
        assert_eq!((p.sent, p.not_accepted, p.not_sent), (1, 0, 1));
        assert_eq!((p.coins_combined, p.coins_unchanged), (2, 0));
        assert_eq!(
            r.status().last_reason,
            Some(caution("tx: txn-already-known")),
            "the retry's refusal, in the caution text"
        );
        assert!(!p.fee_too_low);
    }

    /// P6-X61 (X53-d1 N1): a transport error, then a refusal on the retry
    /// (even for the fee): the first attempt may have reached a peer, so
    /// the retry's refusal is not sent with the caution text around its
    /// reason, no fee offer, and no coin counted unchanged. Red before the
    /// fix: `NotAccepted`, "inputs unchanged", the Priority offer.
    #[test]
    fn a_transport_error_then_a_refusal_is_not_sent_with_the_caution() {
        let mut r = build(1, &[]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        r.record(0, Err(CoreError::Io("connection reset".into())), T0);
        assert_eq!(r.step(T0 + RETRY_SECS, &none), Step::Broadcast(0));
        let fee = "tx: min relay fee not met";
        r.record(
            0,
            Err(CoreError::BroadcastRejected {
                reason: fee.into(),
                fee: true,
            }),
            T0 + RETRY_SECS,
        );
        assert_eq!(states(&r), [S::NotSent]);
        assert_eq!(r.step(T0 + RETRY_SECS, &none), Step::Done);
        let p = r.progress();
        assert_eq!(p.end, Some(ConsolidationEnd::Failed));
        assert_eq!((p.not_accepted, p.not_sent, p.coins_unchanged), (0, 1, 0));
        assert!(!p.fee_too_low, "it may still go through: no fee offer");
        let why = r.status().last_reason.unwrap();
        assert_eq!(why, caution(fee));
        assert!(is_caution(&why));
    }

    /// P6-X61: a refusal that kept the record, then transport errors until
    /// the retries run out: not sent, the caution stays the reason (a
    /// later plain error does not replace it), its coins are not counted
    /// unchanged; another transaction's plain refusal keeps its own coins
    /// counted. Red before the fix: the reason is "connection reset" and 4
    /// coins are counted unchanged.
    #[test]
    fn a_caution_stays_the_reason_and_its_coins_are_not_unchanged() {
        let mut r = build(2, &[]);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        r.record(0, Err(kept("bad-txns-inputs-missingorspent")), T0);
        assert_eq!(r.step(T0, &none), Step::Broadcast(1));
        r.record(
            1,
            Err(CoreError::BroadcastRejected {
                reason: "dust".into(),
                fee: false,
            }),
            T0,
        );
        assert_eq!(r.txs[1].state, S::NotAccepted, "a first refusal");
        for k in 1..=RETRIES {
            let at = T0 + RETRY_SECS * i64::from(k);
            assert_eq!(r.step(at, &none), Step::Broadcast(0));
            r.record(0, Err(CoreError::Io("connection reset".into())), at);
        }
        assert_eq!(states(&r), [S::NotSent, S::NotAccepted]);
        let p = r.progress();
        assert_eq!(p.coins_unchanged, 2, "the plain refusal's two coins only");
        assert_eq!(
            r.status().last_reason,
            Some(caution("bad-txns-inputs-missingorspent"))
        );
        assert!(!is_caution(
            "This payment may still go through; check Activity before sending again (x)."
        ));
    }

    /// Rule 6: a one-round run ends after its last broadcast, without
    /// waiting for a block.
    #[test]
    fn a_one_round_run_ends_after_its_last_broadcast() {
        let mut r = build(2, &[]);
        let (sent, step) = flush(&mut r, T0, &none);
        assert_eq!((sent, step), (vec![0, 1], Step::Done));
        let p = r.progress();
        assert_eq!(p.end, Some(ConsolidationEnd::Completed));
        assert_eq!(p.next_block_eta_unix, None);
    }

    /// Spec §3.4: reserved = the inputs of every `Queued` transaction (the
    /// one in flight included), plus round 1 while a confirm signs; a sent
    /// or refused transaction's inputs leave the set.
    #[test]
    fn reserved_is_the_inputs_of_every_queued_tx() {
        let mut r = build(2, &[&[0, 1]]);
        let all: HashSet<OutPoint> = r.txs.iter().flat_map(|t| t.inputs.clone()).collect();
        assert_eq!(r.reserved().collect::<HashSet<_>>(), all);
        assert_eq!(r.step(T0, &none), Step::Broadcast(0));
        assert_eq!(r.reserved().collect::<HashSet<_>>(), all, "in flight");
        r.record(0, Ok(r.txs[0].txid), T0);
        let left: HashSet<OutPoint> = r.txs[1..].iter().flat_map(|t| t.inputs.clone()).collect();
        assert_eq!(
            r.reserved().collect::<HashSet<_>>(),
            left,
            "sent: its inputs leave"
        );
        assert_eq!(r.step(T0, &none), Step::Broadcast(1));
        r.record(
            1,
            Err(CoreError::BroadcastRejected {
                reason: "x".into(),
                fee: false,
            }),
            T0,
        );
        assert_eq!(
            r.reserved().collect::<HashSet<_>>(),
            r.txs[2].inputs.iter().copied().collect::<HashSet<_>>()
        );
        assert_eq!(r.step(T0, &none), Step::Done, "its dependant is dropped");
        assert_eq!(r.reserved().count(), 0);

        let signing = OutPoint {
            txid: Hash256::of(b"a coin being signed"),
            vout: 0,
        };
        let queued = build(1, &[]);
        let mut want: HashSet<OutPoint> = queued.reserved().collect();
        want.insert(signing);
        let slot = ConsolidationSlot {
            signing: Some(SigningHold {
                run: RunId(2),
                reserved: HashSet::from([signing]),
                stop: false,
            }),
            run: Some(queued),
            ..ConsolidationSlot::default()
        };
        assert_eq!(slot.reserved(), want);
    }

    // -- the loop, in a scripted world

    struct NoNet;

    impl Broadcaster for NoNet {
        fn broadcast<'a>(
            &'a self,
            _tx: &'a RawTx,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>>
        {
            unreachable!("the scripted world sends")
        }
    }

    /// A world where every broadcast is accepted (unless `answers` holds a
    /// scripted answer for it) and every wait brings a block with every
    /// transaction sent so far.
    struct Script {
        slot: ConsolidationSlot,
        generation: u64,
        now: i64,
        tip: u32,
        ledger: HashMap<Txid, LedgerStatus>,
        sent: Vec<Txid>,
        emitted: Vec<ConsolidationProgress>,
        turns: u32,
        /// Runs once, after the first broadcast.
        after_send: Option<AfterSend>,
        /// P6-X61: the broadcaster's next answers, in order (then `Ok`).
        answers: std::collections::VecDeque<Result<(), CoreError>>,
    }

    type AfterSend = Box<dyn FnOnce(&mut Script)>;

    impl Script {
        fn new(run: RunState) -> Self {
            Script {
                slot: ConsolidationSlot {
                    run: Some(run),
                    ..ConsolidationSlot::default()
                },
                generation: 7,
                now: T0,
                tip: 100,
                ledger: HashMap::new(),
                sent: Vec::new(),
                emitted: Vec::new(),
                turns: 0,
                after_send: None,
                answers: std::collections::VecDeque::new(),
            }
        }
    }

    impl World for Script {
        fn locked<R>(&mut self, f: impl FnOnce(Host<'_>) -> R) -> Option<R> {
            self.turns += 1;
            assert!(self.turns < 100, "the loop did not end");
            let ledger = &self.ledger;
            let status = |t: &Txid| ledger.get(t).copied();
            let emitted = &mut self.emitted;
            let mut emit = |p| emitted.push(p);
            Some(f(Host {
                generation: self.generation,
                slot: &mut self.slot,
                status: &status,
                tip: self.tip,
                broadcaster: Some(Arc::new(NoNet)),
                emit: &mut emit,
            }))
        }

        fn broadcast(&mut self, _b: &dyn Broadcaster, tx: &RawTx) -> Result<Txid, CoreError> {
            if let Some(Err(e)) = self.answers.pop_front() {
                return Err(e);
            }
            self.sent.push(tx.txid());
            if let Some(f) = self.after_send.take() {
                f(self);
            }
            Ok(tx.txid())
        }

        fn wait(&mut self, secs: i64) {
            self.now += secs.max(1);
            self.tip += 1;
            for t in &self.sent {
                self.ledger.insert(*t, LedgerStatus::Confirmed);
            }
        }

        fn now(&mut self) -> i64 {
            self.now
        }
    }

    /// P6-X61 (X53-d1 N1), through the loop: the broadcaster refuses the
    /// one transaction but keeps its record (the caution text), the loop
    /// tries again 5 s later, and the retry is refused (the record is
    /// known). The run ends `Failed` with it `NotSent`, no coin counted
    /// unchanged, and the caution as the reason; the last event says the
    /// same. Red before the fix: `NotAccepted` with 2 coins unchanged.
    #[test]
    fn the_loop_ends_a_refused_retry_not_sent_with_the_caution() {
        let mut w = Script::new(build(1, &[]));
        w.answers.push_back(Err(kept("txn-mempool-conflict")));
        w.answers.push_back(Err(CoreError::BroadcastRejected {
            reason: "tx: txn-already-in-mempool".into(),
            fee: false,
        }));
        drive(&mut w, RunId(1), 7);
        let r = w.slot.run.as_ref().unwrap();
        assert_eq!(states(r), [S::NotSent]);
        assert_eq!(r.end, Some(ConsolidationEnd::Failed));
        assert_eq!(w.now, T0 + RETRY_SECS, "one retry, 5 s later");
        let last = w.emitted.last().unwrap();
        assert_eq!(last.end, Some(ConsolidationEnd::Failed));
        assert_eq!(
            (last.not_accepted, last.not_sent, last.coins_unchanged),
            (0, 1, 0)
        );
        assert_eq!(
            r.status().last_reason,
            Some(caution("tx: txn-already-in-mempool"))
        );
    }

    /// The loop sends round 1, waits for the block, sends round 2, ends
    /// `Completed`, and emits every change once.
    #[test]
    fn the_loop_sends_round_by_round_and_emits_every_change() {
        let mut w = Script::new(build(3, &[&[0, 1, 2]]));
        drive(&mut w, RunId(1), 7);
        let r = w.slot.run.as_ref().unwrap();
        let ids: Vec<Txid> = r.txs.iter().map(|t| t.txid).collect();
        assert_eq!(w.sent, ids);
        assert_eq!(r.end, Some(ConsolidationEnd::Completed));
        assert_eq!(
            w.emitted.last().unwrap().end,
            Some(ConsolidationEnd::Completed)
        );
        assert!(
            w.emitted.windows(2).all(|p| p[0] != p[1]),
            "no event without a change"
        );
        assert!(
            w.emitted.iter().any(|p| p.next_block_eta_unix.is_some()),
            "a block wait shows its estimate"
        );
    }

    /// P6-V24b-R: a panic in the thread (here: inside a broadcast) ends the
    /// run. Nothing stays `Queued`, no coin stays reserved, and the slot
    /// is free for the next plan.
    #[test]
    fn a_panic_in_the_thread_ends_the_run_and_frees_its_coins() {
        let mut w = Script::new(build(2, &[&[0, 1]]));
        w.after_send = Some(Box::new(|_: &mut Script| {
            panic!("a broadcaster panic (expected by this test)")
        }));
        drive(&mut w, RunId(1), 7);
        assert_eq!(w.sent.len(), 1, "nothing is sent after the panic");
        assert!(!w.slot.in_progress(), "the slot is free");
        assert_eq!(w.slot.reserved().len(), 0, "no coin stays reserved");
        let r = w.slot.run.as_ref().unwrap();
        assert_eq!(states(r), [S::NotSent, S::NotSent, S::NotSent]);
        assert_eq!(r.end, Some(ConsolidationEnd::Failed));
        assert_eq!(r.status().last_reason.as_deref(), Some(THREAD_PANICKED));
        assert_eq!(
            w.emitted.last().unwrap().end,
            Some(ConsolidationEnd::Failed),
            "the end is emitted"
        );
    }

    /// A Core generation change ends the thread: a stale thread sends
    /// nothing more and leaves the new Core's run alone, even one with the
    /// same id.
    #[test]
    fn a_generation_change_ends_the_thread() {
        let mut w = Script::new(build(1, &[&[0]]));
        w.after_send = Some(Box::new(|w: &mut Script| {
            w.generation += 1;
            w.slot.run = Some(build(1, &[&[0]]));
        }));
        drive(&mut w, RunId(1), 7);
        assert_eq!(w.sent.len(), 1, "a stale thread sends nothing more");
        let r = w.slot.run.as_ref().unwrap();
        assert_eq!(
            states(r),
            [S::Queued, S::Queued],
            "the new Core's run is untouched"
        );
        assert!(
            w.emitted.len() <= 1,
            "nothing emitted for the new Core: {:?}",
            w.emitted
        );
    }
}
