//! Input Consolidation planner (P6-V12; finding 039, MF-22 card C2).
//!
//! Pure planning: given the wallet's coins, a threshold, a destination and a
//! fee rate, [`plan_consolidation`] says which coins go into which
//! transaction of which round, and what each transaction costs. Nothing is
//! built, signed or broadcast here — the Core plan/confirm calls (card V24)
//! turn every [`PlannedTx`] into a draft through the shared builder.
//!
//! The rule (finding 039, decided by Michael 11-22):
//!
//! 1. **Which coins.** A coin a normal send could spend
//!    ([`Coin::is_spendable`]: not immature, not future-locked, not frozen,
//!    not carrying an asset) that is also confirmed at least once
//!    (`Confirmed` or `Final` — a round spends only confirmed coins, finding
//!    039 point 4) and holds strictly less than the threshold. A coin that
//!    costs at least its own value to spend (`amount ≤ input size × rate`)
//!    is skipped and counted as *uneconomic*.
//! 2. **Batches.** At most [`CONSOLIDATE_MAX_INPUTS`] (600) inputs per
//!    transaction, and an estimated size of at most
//!    [`CONSOLIDATE_TX_SIZE_BUDGET`] (100,000 bytes less a 1,000-byte margin)
//!    with every input sized at its real size (148 compressed, 180
//!    uncompressed: finding 025). One output to the destination, no change;
//!    fee = estimated size × rate (≥ 1 sat per byte, since every
//!    [`FeeRate`] is ≥ 1,000 sat/kB); every output clears dust
//!    ([`DUST_P2PKH`]).
//! 3. **Balanced.** The fewest batches the limits allow; the coins, largest
//!    first, are dealt across them in turn (coin `i` → batch `i mod B`), so
//!    the input counts differ by at most one and the sums by at most the
//!    largest coin — no last tiny batch.
//! 4. **Rounds.** A round's transactions are independent. Outputs still
//!    under the threshold become the next round's inputs (they can only be
//!    spent once the round is in a block; card V24 waits). Stop when fewer
//!    than two economic coins under the threshold remain.
//!
//! Order is deterministic: the same coins in any order give the same plan.

use std::cmp::Ordering;

use rl_primitives::tx::OutPoint;

use super::{Coin, DUST_P2PKH, FeeRate, OUTPUT_SIZE_P2PKH, compact_prefix_len, fee_for_size};
use crate::ledger::TxStatus;

/// Most inputs in one consolidation transaction (finding 039:
/// `600 × 148 + 44 = 88,844` bytes, clear of the standard limit).
pub const CONSOLIDATE_MAX_INPUTS: usize = 600;

/// Core's standard size limit (core-src `policy/policy.h:25`
/// `MAX_STANDARD_TX_SIZE = 100000`; a tx of that size or more is refused).
/// Integration note: card V03 adds the same constant to `coinselect` as
/// `MAX_STANDARD_TX_SIZE`; use that one once both are merged.
pub const STANDARD_TX_SIZE_LIMIT: usize = 100_000;

/// The planner's ceiling for one transaction's estimated size: the standard
/// limit less a 1,000-byte margin. The per-input sizes (148/180) are already
/// the low-S worst case, so the margin is pure headroom.
pub const CONSOLIDATE_TX_SIZE_BUDGET: usize = STANDARD_TX_SIZE_LIMIT - 1_000;

/// Safety cap on rounds. Two rounds cover up to 360,000 coins; the cap only
/// guarantees the loop ends whatever the input.
pub const CONSOLIDATE_MAX_ROUNDS: usize = 8;

/// Fixed bytes of a consolidation tx besides the inputs and their count:
/// version 4 + locktime 4 + output count 1 + one P2PKH output 34.
const FIXED_BYTES: usize = 4 + 4 + 1 + OUTPUT_SIZE_P2PKH;

/// Largest input size the planner accepts (bytes). Far above any P2PKH
/// input (148/180); a coin claiming more is not one the planner can size,
/// and the bound keeps every batch at well over two inputs.
pub const CONSOLIDATE_MAX_INPUT_SIZE: usize = 1_000;

/// Room for inputs in one transaction: the budget less the fixed bytes and a
/// 3-byte input count (600 < 65,536).
const INPUT_BYTES_BUDGET: usize = CONSOLIDATE_TX_SIZE_BUDGET - FIXED_BYTES - 3;

/// `size` is an input size the planner accepts.
fn input_size_ok(size: usize) -> bool {
    (1..=CONSOLIDATE_MAX_INPUT_SIZE).contains(&size)
}

/// One coin offered to the planner, with its real input size in bytes.
///
/// Integration note: card V03 adds `input_size` to [`Coin`] itself; once both
/// are merged, fill `input_size` from `coin.input_size` (or drop this field).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationCoin {
    /// The coin (outpoint, amount, status, flags).
    pub coin: Coin,
    /// Bytes this coin adds as an input: 148 for a compressed key, 180 for an
    /// uncompressed imported key (finding 025).
    pub input_size: usize,
}

impl ConsolidationCoin {
    /// The coin may be consolidated (whatever its amount): spendable by a
    /// normal send, confirmed at least once, and with an input size in
    /// `1..=`[`CONSOLIDATE_MAX_INPUT_SIZE`].
    pub fn is_eligible(&self) -> bool {
        self.coin.is_spendable()
            && matches!(self.coin.status, TxStatus::Confirmed | TxStatus::Final)
            && input_size_ok(self.input_size)
    }
}

/// Where a planned input comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputSource {
    /// One of the wallet's coins (round 1 only).
    Coin(OutPoint),
    /// The single output (vout 0) of an earlier round's transaction:
    /// `rounds[round].txs[tx]`, both 0-based. Its txid is known once that
    /// transaction is signed.
    Output {
        /// Index of the earlier round.
        round: usize,
        /// Index of the transaction within that round.
        tx: usize,
    },
}

/// One input of a planned transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanInput {
    /// The coin or earlier output being spent.
    pub source: InputSource,
    /// Its value in satoshi.
    pub amount_sat: u64,
    /// Its input size in bytes.
    pub input_size: usize,
}

/// One planned transaction: these inputs → one output to the destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedTx {
    /// The inputs, largest first.
    pub inputs: Vec<PlanInput>,
    /// Σ input values in satoshi.
    pub inputs_sat: u64,
    /// Estimated serialized size in bytes (per-input sizes, real count
    /// prefix, one P2PKH output).
    pub size_bytes: usize,
    /// Fee in satoshi: [`fee_for_size`] on `size_bytes`.
    pub fee_sat: u64,
    /// The output's value: `inputs_sat − fee_sat` (always ≥ [`DUST_P2PKH`]).
    pub output_sat: u64,
}

/// One round: independent transactions sent together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanRound {
    /// The round's transactions.
    pub txs: Vec<PlannedTx>,
}

impl PlanRound {
    /// Σ fees of the round in satoshi.
    pub fn fee_sat(&self) -> u64 {
        self.txs.iter().map(|t| t.fee_sat).sum()
    }

    /// Σ input values of the round in satoshi.
    pub fn inputs_sat(&self) -> u64 {
        self.txs.iter().map(|t| t.inputs_sat).sum()
    }
}

/// Why a plan has no transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyReason {
    /// No economic coin under the threshold.
    NoCoins,
    /// Exactly one economic coin under the threshold: nothing to combine it
    /// with.
    OneCoin,
}

/// The result of [`plan_consolidation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationPlan<D> {
    /// Where every transaction of every round pays (opaque here).
    pub destination: D,
    /// The threshold in satoshi: coins strictly below it were candidates.
    pub threshold_sat: u64,
    /// The fee rate every transaction pays.
    pub fee_rate: FeeRate,
    /// The rounds, in sending order; empty when there is nothing to do.
    pub rounds: Vec<PlanRound>,
    /// Number of wallet coins consolidated (round 1's inputs).
    pub coins: usize,
    /// Their total value in satoshi.
    pub total_in_sat: u64,
    /// Σ fees over every round in satoshi.
    pub total_fee_sat: u64,
    /// Wallet coins under the threshold that were skipped as uneconomic:
    /// worth at most their own input fee, or (rarely) the smallest coins
    /// dropped so every output clears dust.
    pub uneconomic: usize,
    /// Their total value in satoshi.
    pub uneconomic_sat: u64,
    /// Outputs (or uneconomic outputs) still under the threshold after the
    /// last round — at most one in a normal plan.
    pub remaining_under_threshold: usize,
    /// Set iff `rounds` is empty.
    pub empty_reason: Option<EmptyReason>,
}

impl<D> ConsolidationPlan<D> {
    /// Number of rounds.
    pub fn round_count(&self) -> usize {
        self.rounds.len()
    }

    /// Number of transactions over every round.
    pub fn tx_count(&self) -> usize {
        self.rounds.iter().map(|r| r.txs.len()).sum()
    }
}

/// Estimated size of a consolidation tx with `n_in` inputs totalling
/// `input_bytes`: version 4 + input count (compact size) + inputs + output
/// count 1 + one P2PKH output 34 + locktime 4.
pub fn consolidation_tx_size(n_in: usize, input_bytes: usize) -> usize {
    FIXED_BYTES
        .saturating_add(compact_prefix_len(n_in))
        .saturating_add(input_bytes)
}

/// The input is worth spending at `rate`: its value is more than the fee its
/// own bytes add.
fn is_economic(amount_sat: u64, input_size: usize, rate: FeeRate) -> bool {
    amount_sat > fee_for_size(rate, input_size)
}

/// Largest first; ties by source (coin outpoint txid then vout, earlier
/// outputs by round then tx) so the order never depends on the caller's.
fn order(a: &PlanInput, b: &PlanInput) -> Ordering {
    b.amount_sat
        .cmp(&a.amount_sat)
        .then_with(|| source_order(&a.source, &b.source))
}

/// Total order on sources: wallet coins (txid, vout) before earlier outputs
/// (round, tx).
fn source_order(a: &InputSource, b: &InputSource) -> Ordering {
    match (a, b) {
        (InputSource::Coin(x), InputSource::Coin(y)) => {
            x.txid.cmp(&y.txid).then_with(|| x.vout.cmp(&y.vout))
        }
        (InputSource::Coin(_), InputSource::Output { .. }) => Ordering::Less,
        (InputSource::Output { .. }, InputSource::Coin(_)) => Ordering::Greater,
        (InputSource::Output { round: r1, tx: t1 }, InputSource::Output { round: r2, tx: t2 }) => {
            (r1, t1).cmp(&(r2, t2))
        }
    }
}

/// Plan the consolidation of every eligible coin of `coins` strictly below
/// `threshold_sat` into one output per transaction, paying `destination`, at
/// `fee_rate`.
///
/// `dest_input_size` is the input size of a coin paid to `destination` (148
/// for a compressed-key address, 180 for an uncompressed imported one): it
/// sizes the later rounds' inputs (outside `1..=`[`CONSOLIDATE_MAX_INPUT_SIZE`]
/// there are no later rounds). Coins must have distinct outpoints (the
/// ledger's coin list does).
pub fn plan_consolidation<D>(
    coins: &[ConsolidationCoin],
    threshold_sat: u64,
    destination: D,
    dest_input_size: usize,
    fee_rate: FeeRate,
) -> ConsolidationPlan<D> {
    let mut plan = ConsolidationPlan {
        destination,
        threshold_sat,
        fee_rate,
        rounds: Vec::new(),
        coins: 0,
        total_in_sat: 0,
        total_fee_sat: 0,
        uneconomic: 0,
        uneconomic_sat: 0,
        remaining_under_threshold: 0,
        empty_reason: None,
    };

    // Round 1: the wallet's eligible coins under the threshold.
    let mut candidates = Vec::new();
    for c in coins {
        let amount = c.coin.amount_sat;
        if !c.is_eligible() || amount >= threshold_sat {
            continue;
        }
        if !is_economic(amount, c.input_size, fee_rate) {
            plan.uneconomic += 1;
            plan.uneconomic_sat = plan.uneconomic_sat.saturating_add(amount);
            continue;
        }
        candidates.push(PlanInput {
            source: InputSource::Coin(c.coin.outpoint),
            amount_sat: amount,
            input_size: c.input_size,
        });
    }
    let round = plan_round(candidates, fee_rate);
    plan.uneconomic += round.dropped.len();
    plan.uneconomic_sat = round
        .dropped
        .iter()
        .fold(plan.uneconomic_sat, |s, i| s.saturating_add(i.amount_sat));
    if round.txs.is_empty() {
        plan.empty_reason = Some(if round.left.len() == 1 {
            EmptyReason::OneCoin
        } else {
            EmptyReason::NoCoins
        });
        return plan;
    }
    for tx in &round.txs {
        plan.coins += tx.inputs.len();
        plan.total_in_sat = plan.total_in_sat.saturating_add(tx.inputs_sat);
    }
    plan.rounds.push(PlanRound { txs: round.txs });

    // Later rounds: outputs still under the threshold, until fewer than two
    // economic ones remain.
    loop {
        let r = plan.rounds.len() - 1;
        let mut next = Vec::new();
        for (t, tx) in plan.rounds[r].txs.iter().enumerate() {
            if tx.output_sat >= threshold_sat {
                continue;
            }
            if !input_size_ok(dest_input_size)
                || !is_economic(tx.output_sat, dest_input_size, fee_rate)
            {
                plan.remaining_under_threshold += 1;
                continue;
            }
            next.push(PlanInput {
                source: InputSource::Output { round: r, tx: t },
                amount_sat: tx.output_sat,
                input_size: dest_input_size,
            });
        }
        if next.len() < 2 || plan.rounds.len() >= CONSOLIDATE_MAX_ROUNDS {
            plan.remaining_under_threshold += next.len();
            break;
        }
        let round = plan_round(next, fee_rate);
        plan.remaining_under_threshold += round.dropped.len() + round.left.len();
        if round.txs.is_empty() {
            break;
        }
        plan.rounds.push(PlanRound { txs: round.txs });
    }

    plan.total_fee_sat = plan
        .rounds
        .iter()
        .fold(0u64, |s, r| s.saturating_add(r.fee_sat()));
    plan
}

/// The outcome of planning one round.
struct RoundPlan {
    /// The round's transactions (empty when fewer than two inputs remain).
    txs: Vec<PlannedTx>,
    /// The smallest inputs dropped so every output clears dust.
    dropped: Vec<PlanInput>,
    /// Inputs left over when no transaction was planned (0 or 1).
    left: Vec<PlanInput>,
}

/// Plan one round over economic `inputs`: the fewest balanced batches the
/// limits allow. When an output would fall below dust, the smallest input is
/// dropped and the round re-planned (rare: only coins barely worth their own
/// fee get there).
fn plan_round(mut inputs: Vec<PlanInput>, rate: FeeRate) -> RoundPlan {
    inputs.sort_by(order);
    let mut dropped = Vec::new();
    while inputs.len() >= 2 {
        let txs: Vec<PlannedTx> = deal(&inputs)
            .into_iter()
            .map(|batch| planned_tx(batch, rate))
            .collect();
        if txs
            .iter()
            .all(|t| t.inputs_sat >= t.fee_sat.saturating_add(DUST_P2PKH))
        {
            return RoundPlan {
                txs,
                dropped,
                left: Vec::new(),
            };
        }
        if let Some(smallest) = inputs.pop() {
            dropped.push(smallest);
        }
    }
    RoundPlan {
        txs: Vec::new(),
        dropped,
        left: inputs,
    }
}

/// Deal `inputs` (largest first) across the fewest batches that keep every
/// batch within [`CONSOLIDATE_MAX_INPUTS`] and [`CONSOLIDATE_TX_SIZE_BUDGET`]:
/// input `i` → batch `i mod B`.
fn deal(inputs: &[PlanInput]) -> Vec<Vec<PlanInput>> {
    let n = inputs.len();
    let bytes = inputs
        .iter()
        .fold(0usize, |s, i| s.saturating_add(i.input_size));
    let mut b = n
        .div_ceil(CONSOLIDATE_MAX_INPUTS)
        .max(bytes.div_ceil(INPUT_BYTES_BUDGET))
        .max(1);
    loop {
        let mut batches: Vec<Vec<PlanInput>> = vec![Vec::with_capacity(n / b + 1); b];
        for (i, input) in inputs.iter().enumerate() {
            batches[i % b].push(input.clone());
        }
        // Mixed input sizes can leave one batch over the budget: one more
        // batch. Ends by `b == n` at the latest (one input always fits).
        if b >= n || batches.iter().all(|batch| fits(batch)) {
            return batches;
        }
        b += 1;
    }
}

/// The batch keeps the input cap and the size budget.
fn fits(batch: &[PlanInput]) -> bool {
    batch.len() <= CONSOLIDATE_MAX_INPUTS
        && consolidation_tx_size(batch.len(), input_bytes(batch)) <= CONSOLIDATE_TX_SIZE_BUDGET
}

fn input_bytes(batch: &[PlanInput]) -> usize {
    batch
        .iter()
        .fold(0usize, |s, i| s.saturating_add(i.input_size))
}

/// Size, fee and output of one batch.
fn planned_tx(inputs: Vec<PlanInput>, rate: FeeRate) -> PlannedTx {
    let inputs_sat = inputs
        .iter()
        .fold(0u64, |s, i| s.saturating_add(i.amount_sat));
    let size_bytes = consolidation_tx_size(inputs.len(), input_bytes(&inputs));
    let fee_sat = fee_for_size(rate, size_bytes);
    PlannedTx {
        inputs,
        inputs_sat,
        size_bytes,
        fee_sat,
        output_sat: inputs_sat.saturating_sub(fee_sat),
    }
}
