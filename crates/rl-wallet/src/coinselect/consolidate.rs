//! Input Consolidation planner (P6-V12; finding 039, MF-22 card C2).
//!
//! Pure planning: given the wallet's coins, a threshold, a destination and a
//! fee rate, [`plan_consolidation`] says which coins go into which
//! transaction of which round, and what each transaction costs. Nothing is
//! built, signed or broadcast here — the Core plan/confirm calls (card V24)
//! turn every [`PlannedTx`] into a draft through the shared builder.
//!
//! The rule (finding 039, decided by the owner, 11-22):
//!
//! 1. **Which coins.** A coin a normal send could spend
//!    ([`Coin::is_spendable`]: not immature, not future-locked, not frozen,
//!    not carrying an asset) that is also confirmed at least once
//!    (`Confirmed` or `Final` — a round spends only confirmed coins, finding
//!    039 point 4) and holds strictly less than the threshold. A coin that
//!    costs at least its own value to spend (`amount ≤ input size × rate`,
//!    [`is_economic`]) is skipped and counted as *uneconomic*, confirmed or
//!    not (P6-X61 C1); a spendable coin worth moving but not confirmed yet
//!    is counted as *unconfirmed*; a coin whose input size the planner
//!    cannot use is counted, never dropped silently.
//!    Round 1 holds at most `max_round1_txs` transactions
//!    ([`CONSOLIDATE_MAX_ROUND1_TXS`] in the spec): the largest coins that
//!    fit; the rest are counted as *left for the next run*.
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
//!    largest coin — no last tiny batch. If an output would be dust, whole
//!    batches of the smallest coins are dropped (counted uneconomic, with
//!    any coin past the cap), found in O(log B) deals.
//! 4. **Rounds.** A round's transactions are independent. Outputs still
//!    under the threshold become the next round's inputs (they can only be
//!    spent once the round is in a block; card V24 waits). Stop when fewer
//!    than two economic coins under the threshold remain.
//!
//! Order is deterministic: the same coins in any order give the same plan.

use std::cmp::Ordering;

use rl_primitives::tx::OutPoint;

use super::{
    Coin, DUST_LIMIT_SATS, DUST_P2PKH, FeeRate, OUTPUT_SIZE_P2PKH, compact_prefix_len, fee_for_size,
};
use crate::ledger::{FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus};

/// Most inputs in one consolidation transaction (finding 039:
/// `600 × 148 + 44 = 88,844` bytes, clear of the standard limit).
pub const CONSOLIDATE_MAX_INPUTS: usize = 600;

/// Core's standard size limit (core-src `policy/policy.h:25`
/// `MAX_STANDARD_TX_SIZE = 100000`; a tx of that size or more is refused).
/// Integration note: card V03 adds the same constant to `coinselect` as
/// `MAX_STANDARD_TX_SIZE`; use that one once both are merged.
// TODO(V03): replace with `coinselect::MAX_STANDARD_TX_SIZE` once V03 is on main.
pub const STANDARD_TX_SIZE_LIMIT: usize = 100_000;

/// The spec's cap on round 1 (consolidation-spec §2.2 step 4): at most 100
/// transactions per run (60,000 coins at 600 each, ≤ 5 blocks). Core passes
/// it as `max_round1_txs`.
pub const CONSOLIDATE_MAX_ROUND1_TXS: usize = 100;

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
    // TODO(V03): fill from V03's per-coin input size (its 148/180 constants).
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
    /// worth at most their own input fee (confirmed or not: P6-X61 C1), or
    /// (rarely) the smallest coins dropped so every output clears dust
    /// (with, then, every coin past round 1's cap: smaller still).
    pub uneconomic: usize,
    /// Their total value in satoshi.
    pub uneconomic_sat: u64,
    /// Wallet coins under the threshold that a normal send could spend but
    /// that are not confirmed yet (`Pending`, `Instant`): a round spends
    /// confirmed coins only. P6-X61 C1: only coins worth moving at this
    /// rate ([`is_economic`]); an unconfirmed one that is not counts in
    /// `uneconomic` (waiting for its block would not bring it into a run).
    pub skipped_unconfirmed: usize,
    /// Economic coins under the threshold beyond round 1's cap
    /// (`max_round1_txs`): the smallest ones, for a later run. Zero in an
    /// empty plan, and whenever coins were dropped for dust.
    pub left_for_next_run: usize,
    /// Their total value in satoshi.
    pub left_for_next_run_sat: u64,
    /// Inputs skipped because their input size is outside
    /// `1..=`[`CONSOLIDATE_MAX_INPUT_SIZE`]: wallet coins under the
    /// threshold, plus earlier outputs that a bad `dest_input_size` keeps
    /// out of a later round (those also count in
    /// `remaining_under_threshold`). Zero unless the caller has a bug.
    pub bad_input_size: usize,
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
pub fn is_economic(amount_sat: u64, input_size: usize, rate: FeeRate) -> bool {
    amount_sat > fee_for_size(rate, input_size)
}

/// P6-X81 (dust): a frozen coin the include-dust option may join — dust
/// sized (at most [`DUST_LIMIT_SATS`]), frozen (so a send or the default
/// consolidation never takes it), plain RTM with no asset, future-lock or
/// immature flag, and confirmed or final. The ledger freezes exactly the
/// dust-sized incoming payments; a frozen coin *above* the dust limit was
/// frozen on purpose and stays out of an include-dust run (unfreeze it
/// first).
pub fn is_joinable_dust(coin: &Coin) -> bool {
    coin.amount_sat <= DUST_LIMIT_SATS
        && coin.flags & FLAG_FROZEN != 0
        && coin.flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) == 0
        && matches!(coin.status, TxStatus::Confirmed | TxStatus::Final)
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
/// there are no later rounds; such outputs count in `bad_input_size`). Coins
/// must have distinct outpoints (the ledger's coin list does).
///
/// `max_round1_txs` caps round 1 ([`CONSOLIDATE_MAX_ROUND1_TXS`] per the
/// spec; 0 counts as 1): the largest economic coins that fit are planned,
/// the rest counted in `left_for_next_run`. Later rounds are not capped
/// (they spend at most that many outputs).
///
/// Frozen coins never join (P6-X81 dust is auto-frozen on booking); use
/// [`plan_consolidation_including_dust`] for the opt-in run that joins them.
pub fn plan_consolidation<D>(
    coins: &[ConsolidationCoin],
    threshold_sat: u64,
    destination: D,
    dest_input_size: usize,
    fee_rate: FeeRate,
    max_round1_txs: usize,
) -> ConsolidationPlan<D> {
    plan_consolidation_including_dust(
        coins,
        threshold_sat,
        destination,
        dest_input_size,
        fee_rate,
        max_round1_txs,
        false,
    )
}

/// [`plan_consolidation`] with the P6-X81 "include dust" option: when
/// `include_dust` is true, the frozen coins [`is_joinable_dust`] accepts are
/// joined into round 1 (they are exempt from the spendable and uneconomic
/// skips — joining them is the point). Everything else is byte-identical to
/// the default plan. Privacy trade-off (a dust attack links addresses when
/// dust is spent together with real coins) is the caller's to surface.
pub fn plan_consolidation_including_dust<D>(
    coins: &[ConsolidationCoin],
    threshold_sat: u64,
    destination: D,
    dest_input_size: usize,
    fee_rate: FeeRate,
    max_round1_txs: usize,
    include_dust: bool,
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
        skipped_unconfirmed: 0,
        left_for_next_run: 0,
        left_for_next_run_sat: 0,
        bad_input_size: 0,
        remaining_under_threshold: 0,
        empty_reason: None,
    };

    // Round 1: the wallet's eligible coins under the threshold.
    let mut candidates = Vec::new();
    for c in coins {
        let amount = c.coin.amount_sat;
        // P6-X81: an explicitly included frozen dust coin joins even though
        // it is frozen and uneconomic; every other coin follows the
        // unchanged rules.
        let dust = include_dust && is_joinable_dust(&c.coin);
        // P6-X81: a coin auto-frozen as incoming dust is uneconomic (worth
        // less than the fee to move it) even though the spendable gate below
        // would skip it silently; count it, so the default plan still reports
        // "N inputs are worth less than the fee to move them, so they stay."
        if !dust
            && c.coin.flags & FLAG_FROZEN != 0
            && amount <= DUST_LIMIT_SATS
            && c.coin.flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) == 0
            && matches!(
                c.coin.status,
                TxStatus::Pending | TxStatus::Instant | TxStatus::Confirmed | TxStatus::Final
            )
        {
            plan.uneconomic += 1;
            plan.uneconomic_sat = plan.uneconomic_sat.saturating_add(amount);
            continue;
        }
        if amount >= threshold_sat || (!dust && !c.coin.is_spendable()) {
            continue;
        }
        if !input_size_ok(c.input_size) {
            plan.bad_input_size += 1;
            continue;
        }
        // P6-X61 C1: the fee test comes before the status test, so a coin
        // too small to move counts as uneconomic whether or not it is in a
        // block yet; "unconfirmed" is then only coins a later run takes.
        if !dust && !is_economic(amount, c.input_size, fee_rate) {
            plan.uneconomic += 1;
            plan.uneconomic_sat = plan.uneconomic_sat.saturating_add(amount);
            continue;
        }
        if !dust && !c.is_eligible() {
            // Spendable, sized, economic, so only the status keeps it out.
            plan.skipped_unconfirmed += 1;
            continue;
        }
        candidates.push(PlanInput {
            source: InputSource::Coin(c.coin.outpoint),
            amount_sat: amount,
            input_size: c.input_size,
        });
    }
    let round = plan_round(candidates, fee_rate, max_round1_txs);
    plan.uneconomic += round.dropped;
    plan.uneconomic_sat = plan.uneconomic_sat.saturating_add(round.dropped_sat);
    plan.left_for_next_run = round.over_cap;
    plan.left_for_next_run_sat = round.over_cap_sat;
    if round.txs.is_empty() {
        plan.empty_reason = Some(if round.left == 1 {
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
            if !input_size_ok(dest_input_size) {
                plan.bad_input_size += 1;
                plan.remaining_under_threshold += 1;
                continue;
            }
            if !is_economic(tx.output_sat, dest_input_size, fee_rate) {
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
        let round = plan_round(next, fee_rate, usize::MAX);
        plan.remaining_under_threshold += round.dropped + round.left;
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
    /// The smallest inputs dropped so every output clears dust: count.
    dropped: usize,
    /// Their total value in satoshi.
    dropped_sat: u64,
    /// Inputs left over when no transaction was planned (0 or 1).
    left: usize,
    /// The smallest inputs beyond the cap on transactions: count.
    over_cap: usize,
    /// Their total value in satoshi.
    over_cap_sat: u64,
}

/// Plan one round over economic `inputs`: the largest of them that fit in
/// `max_txs` transactions (the rest are `over_cap`), dealt into the fewest
/// balanced batches the limits allow.
///
/// When an output would fall below dust (rare: only inputs barely worth
/// their own fee get there), the smallest inputs are dropped. With the batch
/// count fixed, dropping an input only lowers its own batch's output (the
/// others keep their inputs: input `i` → batch `i mod B`); only a smaller
/// batch count helps. So the planner drops whole batches: it tries `B − 1,
/// B − 2, B − 4, …` batches, each filled with the largest inputs, then
/// binary-searches back to the most batches whose outputs all clear dust.
/// That is O(log B) deals, not one per dropped input (P6-V12-R: 60,000
/// dust coins took ~50 s). Every plan returned was dealt and checked, so no
/// output is ever dust.
///
/// Once inputs are dropped for dust, the inputs past the cap (smaller
/// still) would be dropped too: they count as dropped, not `over_cap`, so a
/// plan never reports inputs for a next run that would not use them.
fn plan_round(mut all: Vec<PlanInput>, rate: FeeRate, max_txs: usize) -> RoundPlan {
    all.sort_by(order);
    let n = all.len();
    if n < 2 {
        return RoundPlan {
            txs: Vec::new(),
            dropped: 0,
            dropped_sat: 0,
            left: n,
            over_cap: 0,
            over_cap_sat: 0,
        };
    }
    let pre = prefix_bytes(&all);
    let (m0, first) = deal_within(&all, &pre, max_txs.max(1));
    let (inputs, pre) = (&all[..m0], &pre[..=m0]);
    let b0 = first.len();
    let mut best = cleared(first, rate).map(|txs| (m0, txs));
    if best.is_none() {
        // Doubling: B − 1, B − 2, B − 4, … batches (at least one), until
        // one passes; `fail` is the last batch count that did not.
        let mut fail = b0;
        let mut step = 1usize;
        let mut pass = None;
        while fail > 1 {
            let b = b0.saturating_sub(step).max(1);
            let (m, batches) = deal_within(inputs, pre, b);
            match cleared(batches, rate) {
                Some(txs) => {
                    pass = Some((b, m, txs));
                    break;
                }
                None => fail = b,
            }
            step = step.saturating_mul(2);
        }
        // Binary search back: the most batches that pass.
        if let Some((mut ok, mut m, mut txs)) = pass {
            while fail - ok > 1 {
                let b = ok + (fail - ok) / 2;
                let (bm, batches) = deal_within(inputs, pre, b);
                match cleared(batches, rate) {
                    Some(t) => (ok, m, txs) = (b, bm, t),
                    None => fail = b,
                }
            }
            best = Some((m, txs));
        }
    }
    match best {
        // Every output of the first deal clears dust: only the cap left
        // inputs out.
        Some((m, txs)) if m == m0 => RoundPlan {
            txs,
            dropped: 0,
            dropped_sat: 0,
            left: 0,
            over_cap: n - m0,
            over_cap_sat: sum_sat(&all[m0..]),
        },
        // Batches dropped for dust: every smaller input is dropped too.
        Some((m, txs)) => RoundPlan {
            txs,
            dropped: n - m,
            dropped_sat: sum_sat(&all[m..]),
            left: 0,
            over_cap: 0,
            over_cap_sat: 0,
        },
        // Not even one batch of the largest inputs clears dust, and fewer
        // inputs only lower it: the largest is left over, the rest dropped.
        None => RoundPlan {
            txs: Vec::new(),
            dropped: n - 1,
            dropped_sat: sum_sat(&all[1..]),
            left: 1,
            over_cap: 0,
            over_cap_sat: 0,
        },
    }
}

/// The batches as transactions, if every output clears dust.
fn cleared(batches: Vec<Vec<PlanInput>>, rate: FeeRate) -> Option<Vec<PlannedTx>> {
    let txs: Vec<PlannedTx> = batches
        .into_iter()
        .map(|batch| planned_tx(batch, rate))
        .collect();
    txs.iter()
        .all(|t| t.inputs_sat >= t.fee_sat.saturating_add(DUST_P2PKH))
        .then_some(txs)
}

/// `pre[m]` = Σ input sizes of `inputs[..m]`.
fn prefix_bytes(inputs: &[PlanInput]) -> Vec<usize> {
    let mut pre = Vec::with_capacity(inputs.len() + 1);
    let mut s = 0usize;
    pre.push(s);
    for i in inputs {
        s = s.saturating_add(i.input_size);
        pre.push(s);
    }
    pre
}

fn sum_sat(inputs: &[PlanInput]) -> u64 {
    inputs
        .iter()
        .fold(0u64, |s, i| s.saturating_add(i.amount_sat))
}

/// Most leading inputs (`pre` = [`prefix_bytes`]) whose count and bytes
/// fit `b` transactions on average.
fn max_fill(pre: &[usize], b: usize) -> usize {
    let budget = INPUT_BYTES_BUDGET.saturating_mul(b);
    let by_bytes = pre.partition_point(|&s| s <= budget).saturating_sub(1);
    (pre.len() - 1)
        .min(CONSOLIDATE_MAX_INPUTS.saturating_mul(b))
        .min(by_bytes)
}

/// Deal the most leading inputs (sorted, ≥ 2) that make at most `b ≥ 1`
/// batches; returns how many and the batches.
fn deal_within(inputs: &[PlanInput], pre: &[usize], b: usize) -> (usize, Vec<Vec<PlanInput>>) {
    let mut hi = max_fill(pre, b);
    let batches = deal(&inputs[..hi]);
    if batches.len() <= b {
        return (hi, batches);
    }
    // Rare: mixed input sizes pushed one batch over the size budget, so
    // [`deal`] added one. Binary-search the most inputs that make ≤ `b`
    // batches; `min(b, hi)` inputs always do (one batch each at most).
    let mut lo = b.min(hi);
    let mut lo_batches = deal(&inputs[..lo]);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        let d = deal(&inputs[..mid]);
        if d.len() <= b {
            (lo, lo_batches) = (mid, d);
        } else {
            hi = mid;
        }
    }
    (lo, lo_batches)
}

/// Deal `inputs` (largest first) across the fewest batches that keep every
/// batch within [`CONSOLIDATE_MAX_INPUTS`] and [`CONSOLIDATE_TX_SIZE_BUDGET`]:
/// input `i` → batch `i mod B`.
fn deal(inputs: &[PlanInput]) -> Vec<Vec<PlanInput>> {
    #[cfg(test)]
    DEALS.with(|d| d.set(d.get() + 1));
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

#[cfg(test)]
thread_local! {
    /// Calls to [`deal`] on this thread: the re-deal counter (P6-V12-F1).
    static DEALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(i: usize, amount_sat: u64, input_size: usize) -> PlanInput {
        PlanInput {
            source: InputSource::Output { round: 0, tx: i },
            amount_sat,
            input_size,
        }
    }

    fn log2_ceil(n: usize) -> usize {
        (usize::BITS - (n - 1).leading_zeros()) as usize
    }

    fn reset_deals() {
        DEALS.with(|d| d.set(0));
    }

    fn deals() -> usize {
        DEALS.with(std::cell::Cell::get)
    }

    /// The most batches whose outputs all clear dust, by trying every batch
    /// count from the first deal's down (O(B) deals): the reference.
    fn linear_best(mut inputs: Vec<PlanInput>, rate: FeeRate) -> Option<(usize, usize)> {
        inputs.sort_by(order);
        let pre = prefix_bytes(&inputs);
        let (_, first) = deal_within(&inputs, &pre, usize::MAX);
        (1..=first.len()).rev().find_map(|b| {
            let (m, batches) = deal_within(&inputs, &pre, b);
            cleared(batches, rate).map(|txs| (txs.len(), m))
        })
    }

    #[test]
    fn dust_drop_re_deals_a_logarithmic_number_of_times() {
        // 297 sat at 2 sat/B is economic (> 296) but 600 of them leave a
        // 508-sat output (< 546): no batch clears dust. The old planner
        // dropped one coin per deal: 1,000 coins took 999 deals.
        for n in [1_000usize, 4_000, 60_000] {
            let inputs: Vec<PlanInput> = (0..n).map(|i| input(i, 297, 148)).collect();
            reset_deals();
            let r = plan_round(inputs, FeeRate::PRIORITY, usize::MAX);
            let deals = deals();
            assert!(r.txs.is_empty());
            assert_eq!((r.dropped, r.left, r.over_cap), (n - 1, 1, 0));
            assert_eq!(r.dropped_sat, 297 * (n as u64 - 1));
            assert!(deals <= 2 * log2_ceil(n) + 2, "{n} coins: {deals} deals");
        }

        // `k` coins of 300 sat lead, the rest hold 297: a batch clears dust
        // iff it gets at least 13 of the 300s (508 + 3 × 13 ≥ 546), so at
        // most ⌊k / 13⌋ full batches pass. The search must find exactly
        // that many, as the linear reference does, in O(log B) deals.
        for (n, k) in [(6_000usize, 50usize), (60_000, 500)] {
            let inputs: Vec<PlanInput> = (0..n)
                .map(|i| input(i, if i < k { 300 } else { 297 }, 148))
                .collect();
            let want_b = k / 13;
            assert_eq!(
                linear_best(inputs.clone(), FeeRate::PRIORITY),
                Some((want_b, want_b * CONSOLIDATE_MAX_INPUTS))
            );
            reset_deals();
            let r = plan_round(inputs, FeeRate::PRIORITY, usize::MAX);
            let deals = deals();
            assert_eq!(r.txs.len(), want_b);
            let kept: usize = r.txs.iter().map(|t| t.inputs.len()).sum();
            assert_eq!(kept, want_b * CONSOLIDATE_MAX_INPUTS);
            assert_eq!((r.dropped, r.left, r.over_cap), (n - kept, 0, 0));
            assert!(r.txs.iter().all(|t| t.output_sat >= DUST_P2PKH));
            assert!(deals <= 2 * log2_ceil(n) + 2, "{n} coins: {deals} deals");
        }
    }

    #[test]
    fn cap_counts_the_rest_unless_coins_were_dropped_for_dust() {
        // 1 RTM coins, cap 2: 1,200 planned, 300 over the cap.
        let inputs: Vec<PlanInput> = (0..1_500).map(|i| input(i, 100_000_000, 148)).collect();
        let r = plan_round(inputs, FeeRate::PRIORITY, 2);
        assert_eq!(r.txs.len(), 2);
        assert_eq!((r.dropped, r.over_cap), (0, 300));
        assert_eq!(r.over_cap_sat, 300 * 100_000_000);
        // Dust-level coins, cap 1: nothing clears dust, so the coins past
        // the cap are dropped too, never left for a next run.
        let inputs: Vec<PlanInput> = (0..1_500).map(|i| input(i, 297, 148)).collect();
        let r = plan_round(inputs, FeeRate::PRIORITY, 1);
        assert_eq!((r.dropped, r.left, r.over_cap), (1_499, 1, 0));
    }
}
