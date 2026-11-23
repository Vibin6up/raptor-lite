//! Coin selection, fees, change and dust (P3-B2; PLAN §6.5, spec 12 §3.12).
//!
//! [`select`] picks spendable coins to fund a payment of `target` satoshi:
//!
//! 1. **Branch-and-bound** — a budget-bounded exhaustive search for an
//!    *exact* subset whose sum is `target + fee` with no change output.
//! 2. **Largest-first fallback** — when no exact match exists (or the search
//!    hits its node budget), take coins from the largest down until the sum
//!    covers `target + fee`; the surplus becomes change.
//!
//! Exclusions (PLAN §6.5): [`Coin::is_spendable`] is false for `Asset`,
//! `FutureLocked`, `Immature`, `Frozen` and `Unverified` coins, and those
//! never enter a [`Selection`].
//!
//! [`select_future`] (type-7 futures, spec 05 §3.5) is the same machinery
//! with the fee sized on the full tx — P2PKH bytes **plus** the serialized
//! `CFutureTx` payload — and `target` carrying the payment *and* the
//! futures fee (`fee × COIN`).
//!
//! Change goes to a fresh internal-chain address — the caller supplies the
//! index (`GapPolicy::next_address_index(true)`) as `change`. Change below
//! dust ([`DUST_P2PKH`] — 546 sat for P2PKH at the 3,000 sat/kB dust relay
//! fee) is not emitted; it is dropped into the fee instead (the tx pays a
//! slightly higher fee; see [`Selection::actual_fee`]).
//!
//! Fees (spec 12): presets [`FeeRate::ECONOMY`] (1,000 sat/kB),
//! [`FeeRate::NORMAL`] (2,000), [`FeeRate::PRIORITY`] (5,000); custom rates
//! via [`FeeRate::custom`] are floored at the min relay (1,000 sat/kB). The
//! P2PKH size estimate is 148 B per input, 34 B per output, 10 B overhead.
//! The sat/vB ↔ sat/kB (×1,000) conversion happens in exactly one place:
//! [`fee_for_size`].
//!
//! [`select_asset`] (spec 06 §3.6) picks the asset coins for a transfer:
//! only coins of the exact asset id, fungible coins largest-first with the
//! surplus as asset change to a fresh internal address, unique assets an
//! exact whole-coin id match (a range is never split). Asset change is
//! never dust — Core's dust policy exempts asset outputs — so any positive
//! surplus is emitted.

pub mod consolidate;

use std::cmp::Reverse;

use rl_primitives::address::Address;
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, OutPoint};

use crate::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus, UtxoView,
};

/// Size in bytes of one P2PKH input (PLAN §6.5).
pub const INPUT_SIZE_P2PKH: usize = 148;

/// Size in bytes of one P2PKH output (PLAN §6.5).
pub const OUTPUT_SIZE_P2PKH: usize = 34;

/// Fixed per-tx overhead: version, count varints, locktime (PLAN §6.5).
pub const TX_OVERHEAD: usize = 10;

/// P2PKH dust threshold at the dust relay fee (3,000 sat/kB, spec 12):
/// the cost of creating the output (34 B) plus the cost of spending it
/// again (148 B) — `(34 + 148) × 3,000 / 1,000 = 546` sat.
pub const DUST_P2PKH: u64 =
    ((INPUT_SIZE_P2PKH + OUTPUT_SIZE_P2PKH) as u64) * FeeRate::DUST_RELAY / 1_000;

// ── Fees ────────────────────────────────────────────────────────────────────

/// Fee rate in sat/kB — Core's unit (spec 12: min relay 1,000 sat/kB,
/// dust relay 3,000 sat/kB).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FeeRate(u64);

impl FeeRate {
    /// Min relay fee (spec 12); the floor for custom rates.
    pub const MIN_RELAY: u64 = 1_000;

    /// Dust relay fee (spec 12); the rate the dust threshold is priced at.
    pub const DUST_RELAY: u64 = 3_000;

    /// Economy preset: 1,000 sat/kB (PLAN §6.5).
    pub const ECONOMY: FeeRate = FeeRate(1_000);

    /// Normal preset: 2,000 sat/kB (PLAN §6.5).
    pub const NORMAL: FeeRate = FeeRate(2_000);

    /// Priority preset: 5,000 sat/kB (PLAN §6.5).
    pub const PRIORITY: FeeRate = FeeRate(5_000);

    /// Custom rate in sat/kB; must be at least [`FeeRate::MIN_RELAY`].
    pub fn custom(sat_per_kb: u64) -> Result<Self, SelectError> {
        if sat_per_kb < Self::MIN_RELAY {
            return Err(SelectError::FeeBelowMinRelay {
                sat_per_kb,
                min_relay: Self::MIN_RELAY,
            });
        }
        Ok(Self(sat_per_kb))
    }

    /// The rate in sat/kB.
    #[inline]
    pub const fn sat_per_kb(self) -> u64 {
        self.0
    }
}

/// Estimated fee in satoshi for a `size`-byte tx at `rate`:
/// `size × rate ÷ 1,000`, truncated.
///
/// This is the single sat/vB ↔ sat/kB conversion in the crate (the ×1,000
/// boundary): every fee in the wallet is computed through here.
#[inline]
pub fn fee_for_size(rate: FeeRate, size: usize) -> u64 {
    (size as u64) * rate.sat_per_kb() / 1_000
}

/// Size estimate in bytes of a P2PKH-only tx with `n_in` inputs and `n_out`
/// outputs: 148 B per input, 34 B per output, 10 B overhead (PLAN §6.5).
#[inline]
pub fn p2pkh_tx_size(n_in: usize, n_out: usize) -> usize {
    n_in * INPUT_SIZE_P2PKH + n_out * OUTPUT_SIZE_P2PKH + TX_OVERHEAD
}

/// Length in bytes of the compact-size varint prefix that encodes `n`
/// (Bitcoin varint: 1 byte below 0xFD, 3 below 2³², 5 otherwise).
#[inline]
pub fn compact_prefix_len(n: usize) -> usize {
    if n < 0xfd {
        1
    } else if (n as u32) <= 0xffff {
        3
    } else {
        5
    }
}

// ── Coins ───────────────────────────────────────────────────────────────────

/// A coin (unspent output) offered to [`select`]. Mirrors one row of the
/// ledger's `utxos` table: outpoint + amount + tx state + coin flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coin {
    /// The output being spent.
    pub outpoint: OutPoint,
    /// The coin's value in satoshi.
    pub amount_sat: u64,
    /// State of the creating tx (PLAN §6.3).
    pub status: TxStatus,
    /// Ledger coin-flag bitmask (PLAN §6.3): [`crate::ledger::FLAG_IMMATURE`] |
    /// [`crate::ledger::FLAG_FUTURE_LOCKED`] | [`crate::ledger::FLAG_ASSET`] |
    /// [`crate::ledger::FLAG_FROZEN`].
    pub flags: u32,
}

impl Coin {
    /// The coin is eligible for coin selection (PLAN §6.5): the creating
    /// tx is live — `Pending`, `Instant`, `Confirmed` or `Final` (never
    /// `Unverified`, and `Conflicted`/`Dropped` are terminal anyway) — and
    /// none of the exclusion flags (`Asset`, `FutureLocked`, `Immature`,
    /// `Frozen`) is set.
    ///
    /// A type-7 lock output (`FutureLocked`) only reaches selection through
    /// [`crate::ledger::Ledger::selectable_utxos`], which evaluates the
    /// triggers — the same rule the balances use (`future_mature`, spec 05
    /// §3.5) — at the moment of listing and hands down a view with the flag
    /// cleared once the lock is mature; a coin lifted straight from a raw
    /// view (still flagged) stays excluded here.
    ///
    /// This gate states that `Pending` is *live*, not who authored it:
    /// foreign `Pending` coins (peer-delivered unsigned spends) never reach
    /// selection — the ledger filters them in
    /// [`crate::ledger::Ledger::selectable_utxos`] (Fable F17), so only
    /// own-change `Pending` coins can ever be offered to `select`.
    #[inline]
    pub fn is_spendable(&self) -> bool {
        matches!(
            self.status,
            TxStatus::Pending | TxStatus::Instant | TxStatus::Confirmed | TxStatus::Final
        ) && (self.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_FROZEN)) == 0
    }
}

impl From<&UtxoView> for Coin {
    /// Lift one ledger `utxos` row into a [`Coin`].
    fn from(u: &UtxoView) -> Self {
        Self {
            outpoint: OutPoint {
                txid: u.txid,
                vout: u.vout,
            },
            amount_sat: u.amount_sat,
            status: u.status,
            flags: u.flags,
        }
    }
}

// ── Result and error ────────────────────────────────────────────────────────

/// The result of [`select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// The selected coins (all spendable), in input order — largest first.
    pub coins: Vec<Coin>,
    /// Total input value in satoshi.
    pub inputs_sat: u64,
    /// Estimated fee in satoshi, [`fee_for_size`] on `size_bytes`: the tx
    /// that will actually be built — `coins.len()` inputs, one output when
    /// `change_sat == 0`, two otherwise.
    pub fee_sat: u64,
    /// Estimated size in bytes of that tx.
    pub size_bytes: usize,
    /// Change in satoshi: the surplus over `target + fee_sat`. 0 means no
    /// change output — either an exact match, or a sub-dust surplus that
    /// was dropped into the fee (see `dropped_change_sat`).
    pub change_sat: u64,
    /// The internal-chain address index the change output goes to — the
    /// caller's `GapPolicy::next_address_index(true)`; `None` when
    /// `change_sat == 0`.
    pub change_index: Option<u32>,
    /// Sub-dust surplus in satoshi that was absorbed into the fee because
    /// the change output would have been below [`DUST_P2PKH`]. 0 unless a
    /// change was dropped.
    pub dropped_change_sat: u64,
}

impl Selection {
    /// The fee the built tx actually pays: `inputs − target − change`.
    /// Equals `fee_sat` unless sub-dust change was dropped, in which case
    /// the tx also carries the fee of the suppressed 34-byte change output
    /// plus the dropped surplus (up to one sat off by rounding).
    #[inline]
    pub fn actual_fee(&self, target: u64) -> u64 {
        self.inputs_sat
            .saturating_sub(target)
            .saturating_sub(self.change_sat)
    }

    /// Number of outputs in the built tx: the payment, plus a change
    /// output when `change_sat > 0`.
    #[inline]
    pub fn n_outputs(&self) -> usize {
        1 + usize::from(self.change_sat > 0)
    }
}

/// Coin-selection failure (typed; AGENTS rule 5).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SelectError {
    /// No subset of the spendable coins covers `target + fee`.
    #[error("insufficient funds: required {required} sat, {available} sat available")]
    InsufficientFunds {
        /// `target` plus the fee for spending every spendable coin — the
        /// minimum total the wallet would need.
        required: u64,
        /// Total value of the spendable coins only.
        available: u64,
    },
    /// A custom fee rate below the min relay (spec 12).
    #[error("fee rate {sat_per_kb} sat/kB is below the min relay ({min_relay} sat/kB)")]
    FeeBelowMinRelay {
        /// The rejected rate in sat/kB.
        sat_per_kb: u64,
        /// The min relay floor, for the message.
        min_relay: u64,
    },
    /// Change was disabled (`change: None`) and no exact match exists: the
    /// smallest covering set overshoots by `excess_sat` (≥ dust) and the
    /// surplus has nowhere to go.
    #[error(
        "no changeless selection: smallest covering set overshoots by {excess_sat} sat with change disabled"
    )]
    OvershootWithoutChange {
        /// The overshoot in satoshi (always ≥ [`DUST_P2PKH`]).
        excess_sat: u64,
    },
    /// An asset send target is not a positive whole number of base units,
    /// or — for a unique asset — not a whole number of ids (`COIN` base
    /// units per id, spec 06 §3.6).
    #[error("invalid asset send target: {target} base units")]
    InvalidTarget {
        /// The rejected target in base units.
        target: i64,
    },
    /// No selectable coin of the asset exists at all.
    #[error("no selectable coins for asset {asset_id}")]
    NoCoins {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// No subset of the asset's selectable coins covers the target amount
    /// (fungible assets — the surplus would have been change).
    #[error(
        "insufficient asset funds: {asset_id} requires {required} base units, {available} available"
    )]
    AssetInsufficient {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The requested amount in base units.
        required: i64,
        /// Total amount of the selectable coins in base units.
        available: i64,
    },
    /// No subset of the unique-asset coins matches the requested ids
    /// exactly: raptor-lite spends unique coins whole (never splits a
    /// coin's id range), so a non-matching send is refused rather than
    /// minting change ranges.
    #[error(
        "no exact unique-id match for {asset_id}: need {target} base units, {available} available"
    )]
    UniqueInsufficient {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The requested amount in base units (a multiple of COIN).
        target: i64,
        /// Total id count of the selectable unique coins, in base units.
        available: i64,
    },
}

// ── Selection ───────────────────────────────────────────────────────────────

/// Select coins to fund a payment of `target` satoshi at `fee_rate`.
///
/// `change` is the internal-chain address index the change output goes to
/// (the caller's `GapPolicy::next_address_index(true)`); `None` disables
/// change outputs. Excluded coins (see [`Coin::is_spendable`]) are ignored.
///
/// Branch-and-bound runs first — it finds an exact match (no change) when
/// one exists; when it finds none, the largest-first fallback takes coins
/// from the largest down and routes the surplus to change, dropping
/// sub-dust change into the fee. Insufficient funds report
/// [`SelectError::InsufficientFunds`] with `required` and `available`
/// counting spendable coins only.
pub fn select(
    coins: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    select_impl(coins, target, fee_rate, change, 0)
}

/// Select coins to fund a type-7 future (spec 05 §3.5, spec 04 §3.5).
///
/// `target` is the *total* funding requirement — the payment amount **plus**
/// the futures fee in satoshi (`fee × COIN`, the value the caller read from
/// spork 22 — the wallet cannot read sporks itself). The miner fee on top
/// is sized on the full tx, i.e. `p2pkh_tx_size` **plus** the serialized
/// `CFutureTx` payload (`payload_len`, 84 bytes for the standard payload)
/// and its compact-size prefix — mirroring Core's `CreateTransaction`,
/// which raises the min-relay floor by `nExtraPayloadSize` (wallet.cpp
/// `SendMoney`/fee sizing).
///
/// Otherwise identical to [`select`] (same BnB + largest-first machinery,
/// same errors). `payload_len` is the length of the payload bytes *after*
/// the varint prefix; the prefix itself is added here.
pub fn select_future(
    coins: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
    payload_len: usize,
) -> Result<Selection, SelectError> {
    let extra = payload_len.saturating_add(compact_prefix_len(payload_len));
    select_impl(coins, target, fee_rate, change, extra)
}

/// Select coins to fund a fee-included send (P6-M4b): `total` is the TOTAL
/// sent — the payment plus the miner fee — and the fee comes out of the
/// recipient's output (the recipient gets `total − fee`), so exactly
/// `total` leaves the wallet and the change (`inputs − total`) comes back.
/// Selection therefore covers `total` itself — never `total + fee`:
///
///   * branch-and-bound first: a subset summing EXACTLY to `total` (no fee
///     term — with no change output the fee is paid entirely out of the
///     recipient output, `inputs = total`); the fee is then sized for that
///     subset's one-output tx;
///   * otherwise the largest-first fallback takes coins until the surplus
///     over `total` reaches [`DUST_P2PKH`]: the change output carries
///     `inputs − total`, the fee is sized for the final two-output tx and
///     comes out of the recipient output, and `inputs − change = total`;
///   * no prefix reaching `total + dust` exists (and no exact match was
///     found) → [`SelectError::InsufficientFunds`] with `required`
///     `total + dust`: a sub-dust surplus cannot be absorbed into the fee,
///     because the typed total must be what leaves the wallet.
///
/// `change` has the same meaning as for [`select`] (the internal-chain
/// address index the change output goes to; `None` disables change
/// outputs — then only an exact match can succeed, and any surplus is
/// refused as [`SelectError::OvershootWithoutChange`]). Same errors as
/// [`select`]. The caller still refuses a recipient share (`total − fee`)
/// below dust — this function sizes the fee for the final tx but does not
/// know the recipient script's dust threshold.
pub fn select_fee_included(
    coins: &[Coin],
    total: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    let mut spendable: Vec<Coin> = coins.iter().filter(|c| c.is_spendable()).cloned().collect();
    spendable.sort_by(|a, b| {
        b.amount_sat
            .cmp(&a.amount_sat)
            .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
            .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
    });

    // Exact match (no change): a subset summing exactly to `total`. The
    // search runs at a zero fee rate so the required sum is `total`
    // itself — the fee rides on top, paid from the recipient output, so
    // adding an input must not raise the requirement (a constant
    // requirement only prunes tighter, never looser).
    if let Some(sel) = branch_and_bound(&spendable, total, FeeRate(0), 0) {
        let size = p2pkh_tx_size(sel.coins.len(), 1);
        return Ok(Selection {
            coins: sel.coins,
            inputs_sat: sel.inputs_sat,
            fee_sat: fee_for_size(fee_rate, size),
            size_bytes: size,
            change_sat: 0,
            change_index: None,
            dropped_change_sat: 0,
        });
    }

    // Two outputs (payment + change): the smallest prefix whose surplus
    // over `total` reaches dust — the change output is legal from there,
    // and `inputs − change = total` no matter how large the surplus is.
    if let Some(idx) = change {
        let (k, sum) = prefix_surplus(&spendable, total, DUST_P2PKH);
        if sum >= total.saturating_add(DUST_P2PKH) {
            let size = p2pkh_tx_size(k, 2);
            return Ok(Selection {
                coins: spendable[..k].to_vec(),
                inputs_sat: sum,
                fee_sat: fee_for_size(fee_rate, size),
                size_bytes: size,
                change_sat: sum - total,
                change_index: Some(idx),
                dropped_change_sat: 0,
            });
        }
        // No exact match and no legal change output: a real shortfall.
        // `required` is the minimum feasible total (an exact match was
        // already searched for — it needs exactly `total`; a change send
        // needs `total + dust`).
        return Err(SelectError::InsufficientFunds {
            required: total.saturating_add(DUST_P2PKH),
            available: sum,
        });
    }

    // Change disabled: only an exact match succeeds (already searched for
    // above). Any surplus — dust or not — has nowhere to go: absorbing it
    // into the fee would make more than the typed total leave the wallet.
    let (_k, sum) = prefix_surplus(&spendable, total, 1);
    if sum < total {
        return Err(SelectError::InsufficientFunds {
            required: total,
            available: sum,
        });
    }
    Err(SelectError::OvershootWithoutChange {
        excess_sat: sum - total,
    })
}

/// The largest-first prefix whose surplus over `total` reaches
/// `surplus_min` (or all spendable coins taken): the count and the sum.
fn prefix_surplus(spendable: &[Coin], total: u64, surplus_min: u64) -> (usize, u64) {
    let mut sum: u64 = 0;
    let mut k = 0usize;
    while k < spendable.len() && sum.saturating_sub(total) < surplus_min {
        sum = sum.saturating_add(spendable[k].amount_sat);
        k += 1;
    }
    (k, sum)
}

/// Shared core of [`select`] and [`select_future`]: `extra` is the number
/// of payload bytes (plus their varint prefix) added to every tx-size
/// estimate, so the fee covers them.
fn select_impl(
    coins: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
    extra: usize,
) -> Result<Selection, SelectError> {
    let mut spendable: Vec<Coin> = coins.iter().filter(|c| c.is_spendable()).cloned().collect();
    spendable.sort_by(|a, b| {
        b.amount_sat
            .cmp(&a.amount_sat)
            .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
            .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
    });

    if let Some(sel) = branch_and_bound(&spendable, target, fee_rate, extra) {
        return Ok(sel);
    }
    largest_first(&spendable, target, fee_rate, change, extra)
}

/// Node budget for the branch-and-bound search; beyond it the search aborts
/// and the largest-first fallback decides deterministically.
const BB_NODE_BUDGET: u64 = 4_000_000;

/// Coin-count guard: above this the search is skipped (its recursion depth
/// tracks the coin count). 2^21 − 1 ≈ 2.1 M nodes, so the budget always
/// covers an exhaustive search of ≤ 20 coins.
const BB_MAX_COINS: usize = 4_096;

/// `target` plus the fee of a no-change (single-output) tx of `n_in`
/// inputs and `extra` payload bytes — what a branch-and-bound subset must
/// reach exactly.
fn required_no_change(target: u64, rate: FeeRate, n_in: usize, extra: usize) -> u64 {
    target.saturating_add(fee_for_size(
        rate,
        p2pkh_tx_size(n_in, 1).saturating_add(extra),
    ))
}

/// Branch-and-bound over `coins` (largest first): find a subset whose sum is
/// exactly `target + fee` (no change). Returns `None` when no exact match
/// exists or the search hit [`BB_NODE_BUDGET`]/[`BB_MAX_COINS`].
fn branch_and_bound(coins: &[Coin], target: u64, rate: FeeRate, extra: usize) -> Option<Selection> {
    let n = coins.len();
    if n == 0 || n > BB_MAX_COINS {
        return None;
    }

    // Suffix sums and, for each suffix, the maximum by which the
    // (sum − required) gap can still shrink: adding one input raises the
    // required fee by at most `delta_max`, so a coin shrinks the gap by at
    // most `delta_max − amount` (small coins can claw back an overshoot,
    // large ones widen it).
    let delta_max = INPUT_SIZE_P2PKH as u64 * rate.sat_per_kb() / 1_000 + 1;
    let mut suffix = vec![0u64; n + 1];
    let mut shrink = vec![0u64; n + 1];
    for i in (0..n).rev() {
        let c = coins[i].amount_sat;
        suffix[i] = suffix[i + 1].saturating_add(c);
        shrink[i] = shrink[i + 1].saturating_add(delta_max.saturating_sub(c));
    }

    let mut state = Bb {
        coins,
        suffix: &suffix,
        shrink: &shrink,
        target,
        rate,
        extra,
        budget: BB_NODE_BUDGET,
        aborted: false,
        chosen: Vec::new(),
        found: None,
    };
    state.dfs(0, 0, 0);
    if state.aborted || state.found.is_none() {
        return None;
    }

    let idx = state.found.unwrap_or_default();
    let sel_coins: Vec<Coin> = idx.iter().map(|&i| coins[i].clone()).collect();
    let inputs: u64 = sel_coins.iter().map(|c| c.amount_sat).sum();
    let size = p2pkh_tx_size(idx.len(), 1).saturating_add(extra);
    Some(Selection {
        coins: sel_coins,
        inputs_sat: inputs,
        fee_sat: fee_for_size(rate, size),
        size_bytes: size,
        change_sat: 0,
        change_index: None,
        dropped_change_sat: 0,
    })
}

/// Shared state of the branch-and-bound depth-first search.
struct Bb<'a> {
    coins: &'a [Coin],
    /// Suffix sums: everything from index `i` upward.
    suffix: &'a [u64],
    /// Per-suffix max possible gap shrink (see [`branch_and_bound`]).
    shrink: &'a [u64],
    target: u64,
    rate: FeeRate,
    /// Extra payload bytes added to every size/fee estimate.
    extra: usize,
    budget: u64,
    /// Set when the node budget ran out — the result is then invalid.
    aborted: bool,
    /// Indices of the currently descended take-branch.
    chosen: Vec<usize>,
    /// The exact subset found (indices into `coins`), if any.
    found: Option<Vec<usize>>,
}

impl<'a> Bb<'a> {
    /// Depth-first search for the exact subset. `i` is the next coin index
    /// to decide on, `sum`/`n_in` the running selection. Prunes: a subtree
    /// that cannot reach the requirement even using everything left, and
    /// an overshoot that nothing left can claw back (see `shrink`).
    fn dfs(&mut self, i: usize, sum: u64, n_in: usize) {
        if self.found.is_some() || self.aborted {
            return;
        }
        self.budget -= 1;
        if self.budget == 0 {
            self.aborted = true;
            return;
        }

        let req = required_no_change(self.target, self.rate, n_in, self.extra);
        if sum == req {
            self.found = Some(self.chosen.clone());
            return;
        }
        // Even everything left cannot reach the requirement → prune.
        if sum.saturating_add(self.suffix[i]) < req {
            return;
        }
        // An overshoot that nothing left can claw back to exact → prune.
        if sum > req && sum - req > self.shrink[i] {
            return;
        }

        // Take coin `i` first (prefer larger coins), then skip it.
        self.chosen.push(i);
        self.dfs(
            i + 1,
            sum.saturating_add(self.coins[i].amount_sat),
            n_in + 1,
        );
        if self.found.is_none() && !self.aborted {
            self.chosen.pop();
            self.dfs(i + 1, sum, n_in);
        }
    }
}

/// Largest-first fallback: take coins from the largest down until the sum
/// covers `target + fee` (fees sized with the change output when `change`
/// is allowed); route the surplus to change, dropping sub-dust change into
/// the fee. When change is allowed but no prefix covers the two-output
/// requirement, fall back to the smallest prefix covering the one-output
/// requirement (no change output, surplus in `dropped_change_sat`); a real
/// shortfall reports `InsufficientFunds` at the one-output requirement —
/// the minimum — in both cases. Every size estimate includes `extra`
/// payload bytes (0 for [`select`], the `CFutureTx` payload for
/// [`select_future`]).
fn largest_first(
    spendable: &[Coin],
    target: u64,
    rate: FeeRate,
    change: Option<u32>,
    extra: usize,
) -> Result<Selection, SelectError> {
    let n_out = 1 + usize::from(change.is_some());
    let mut sum: u64 = 0;
    let mut k = 0usize;
    while k < spendable.len()
        && sum
            < target.saturating_add(fee_for_size(
                rate,
                p2pkh_tx_size(k, n_out).saturating_add(extra),
            ))
    {
        sum = sum.saturating_add(spendable[k].amount_sat);
        k += 1;
    }

    let req = target.saturating_add(fee_for_size(
        rate,
        p2pkh_tx_size(k, n_out).saturating_add(extra),
    ));
    if sum < req {
        // Every spendable coin taken and still short: no subset can do
        // better (every prefix fell short, and a subset never exceeds its
        // prefix).
        match change {
            // No change address: a real shortfall at the one-output
            // requirement — the minimum (the error doc's promise).
            None => {
                return Err(SelectError::InsufficientFunds {
                    required: req,
                    available: sum,
                });
            }
            // Change allowed but the two-output requirement unreachable:
            // fall back to the one-output requirement instead of reporting
            // the over-reported two-output `req`.
            Some(_) => {
                let mut sum1: u64 = 0;
                let mut m = 0usize;
                while m < spendable.len()
                    && sum1
                        < target.saturating_add(fee_for_size(
                            rate,
                            p2pkh_tx_size(m, 1).saturating_add(extra),
                        ))
                {
                    sum1 = sum1.saturating_add(spendable[m].amount_sat);
                    m += 1;
                }
                let req1 = target.saturating_add(fee_for_size(
                    rate,
                    p2pkh_tx_size(m, 1).saturating_add(extra),
                ));
                if sum1 < req1 {
                    // No prefix covers even the one-output requirement: a
                    // real shortfall, reported at that minimum.
                    return Err(SelectError::InsufficientFunds {
                        required: req1,
                        available: sum1,
                    });
                }
                // The smallest largest-first prefix covering the one-output
                // requirement, as a no-change selection: the surplus goes
                // to `dropped_change_sat`, whatever its size — it is always
                // smaller than the fee of a change output (else this prefix
                // would have covered the two-output requirement), so it can
                // never fund one. Change was allowed, not disabled, so
                // `OvershootWithoutChange` never applies on this path.
                let size = p2pkh_tx_size(m, 1).saturating_add(extra);
                return Ok(Selection {
                    coins: spendable[..m].to_vec(),
                    inputs_sat: sum1,
                    fee_sat: fee_for_size(rate, size),
                    size_bytes: size,
                    change_sat: 0,
                    change_index: None,
                    dropped_change_sat: sum1.saturating_sub(req1),
                });
            }
        }
    }

    let coins: Vec<Coin> = spendable[..k].to_vec();
    let excess = sum.saturating_sub(req);

    let no_change = |coins: Vec<Coin>, inputs: u64, excess: u64| Selection {
        coins,
        inputs_sat: inputs,
        fee_sat: fee_for_size(rate, p2pkh_tx_size(k, 1).saturating_add(extra)),
        size_bytes: p2pkh_tx_size(k, 1).saturating_add(extra),
        change_sat: 0,
        change_index: None,
        dropped_change_sat: excess,
    };

    match change {
        Some(idx) => {
            if excess >= DUST_P2PKH {
                let size = p2pkh_tx_size(k, 2).saturating_add(extra);
                Ok(Selection {
                    coins,
                    inputs_sat: sum,
                    fee_sat: fee_for_size(rate, size),
                    size_bytes: size,
                    change_sat: excess,
                    change_index: Some(idx),
                    dropped_change_sat: 0,
                })
            } else {
                // Sub-dust surplus (incl. zero): no change output; the
                // surplus is dropped into the fee.
                Ok(no_change(coins, sum, excess))
            }
        }
        None => {
            if excess >= DUST_P2PKH {
                // No exact match (branch-and-bound ran first) and no change
                // address: the surplus has nowhere to go.
                Err(SelectError::OvershootWithoutChange { excess_sat: excess })
            } else {
                Ok(no_change(coins, sum, excess))
            }
        }
    }
}

// ── Asset coin selection (spec 06 §3.6) ────────────────────────────────────

/// Base units per whole asset coin — Core's `COIN`. A unique asset's
/// `nAmount` counts its ids as `nAmount / COIN` (spec 06 §3.6: the range is
/// `[uniqueId, uniqueId + nAmount/COIN)`).
pub const ASSET_COIN: i64 = 100_000_000;

/// An asset-transfer coin offered to [`select_asset`] — one ledger `utxos`
/// row with `FLAG_ASSET`: outpoint + the coin's full `CAssetTransfer`
/// (asset id, amount in base units, and the first unique id for unique
/// assets) plus spendability state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetCoin {
    /// The output being spent.
    pub outpoint: OutPoint,
    /// The coin's full on-chain script (the 25-byte P2PKH prefix plus the
    /// `OP_ASSET_ID` payload) — carried straight into
    /// [`crate::builder::SpendInput::prev_script`].
    pub prev_script: Vec<u8>,
    /// The asset id (txid hex, display order, of the creating NewAsset tx).
    pub asset_id: String,
    /// Whether the asset is unique (NFT-like; each unit is an id).
    pub is_unique: bool,
    /// The first unique id held (present iff `is_unique`; the range is
    /// `[unique_id, unique_id + amount / ASSET_COIN)`).
    pub unique_id: Option<u64>,
    /// The held amount in base units (always ≥ 0 in the ledger).
    pub amount: i64,
    /// State of the creating tx (PLAN §6.3).
    pub status: TxStatus,
    /// Ledger coin-flag bitmask (PLAN §6.3).
    pub flags: u32,
}

impl AssetCoin {
    /// Lift one ledger `utxos` row into an [`AssetCoin`], reconstructing the
    /// coin's full script from its payee address and `CAssetTransfer` — the
    /// ledger stores no scripts, but the asset script is fully determined
    /// by them (spec 06 §3.6). `None` when the row is not an asset coin,
    /// its address is not a P2PKH of `params`, or the transfer's script
    /// cannot be built (a PUSHDATA2-length id).
    pub fn from_view(view: &UtxoView, params: &Params) -> Option<Self> {
        if view.flags & FLAG_ASSET == 0 {
            return None;
        }
        let asset_id = view.asset_id.as_deref()?;
        let amount = view.asset_amount?;
        let transfer = AssetTransfer {
            asset_id: asset_id.to_string(),
            is_unique: view.asset_unique_id.is_some(),
            unique_id: view.asset_unique_id,
            amount,
        };
        let Address::P2pkh(hash) = Address::parse(&view.address, params).ok()? else {
            return None;
        };
        let script = Script::p2pkh_asset_transfer(hash, &transfer)
            .ok()?
            .as_bytes()
            .to_vec();
        Some(Self {
            outpoint: OutPoint {
                txid: view.txid,
                vout: view.vout,
            },
            prev_script: script,
            asset_id: asset_id.to_string(),
            is_unique: transfer.is_unique,
            unique_id: transfer.unique_id,
            amount,
            status: view.status,
            flags: view.flags,
        })
    }

    /// The coin is eligible for asset selection: the creating tx is live
    /// (the same rule as [`Coin::is_spendable`]) and it is not frozen. The
    /// `Asset` flag is required, so an asset coin can never leak into RTM
    /// selection (and [`Coin::is_spendable`] excludes it in the other
    /// direction).
    pub fn is_selectable(&self) -> bool {
        matches!(
            self.status,
            TxStatus::Pending | TxStatus::Instant | TxStatus::Confirmed | TxStatus::Final
        ) && self.flags & FLAG_ASSET != 0
            && self.flags & FLAG_FROZEN == 0
    }

    /// The number of unique ids held (`amount / ASSET_COIN`; 0 for
    /// fungible coins).
    #[inline]
    pub fn unique_count(&self) -> i64 {
        i64::from(self.is_unique) * self.amount / ASSET_COIN
    }
}

/// The result of [`select_asset`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetSelection {
    /// The selected asset coins, in input order (largest first for
    /// fungible; unique-id ascending for unique).
    pub coins: Vec<AssetCoin>,
    /// Total input amount in base units (Σ `coin.amount`).
    pub inputs_amount: i64,
    /// The change amount in base units: `inputs_amount − target`. 0 means
    /// no asset change output (always 0 for unique assets — the send is an
    /// exact id match).
    pub change_amount: i64,
    /// The internal-chain index the change output goes to — the caller's
    /// `GapPolicy::next_address_index(true)`; `None` when
    /// `change_amount == 0`.
    pub change_index: Option<u32>,
}

/// Select asset coins to send `target` base units of `asset_id`
/// (spec 06 §3.6).
///
/// Only selectable coins of the exact asset id are considered — another
/// asset's coins can never satisfy this asset's sum rule
/// (`checkAssetsOutputs`, spec 06 §3.6).
///
/// **Fungible assets**: coins are taken largest-first until the sum covers
/// `target`; the surplus becomes asset change and goes to a fresh internal
/// address (the caller's `GapPolicy::next_address_index(true)` as
/// `change`). With `change == None` a positive surplus has nowhere to go
/// ([`SelectError::OvershootWithoutChange`]). Asset change is never dust —
/// Core's dust policy exempts asset outputs (policy.cpp @458a069), so any
/// positive surplus is emitted.
///
/// **Unique assets**: the send is an *exact* id match — a subset whose ids
/// sum to exactly `target / ASSET_COIN`. `target` must be a whole multiple
/// of [`ASSET_COIN`]. raptor-lite spends unique coins whole (never splits a
/// coin's id range), so a non-matching send is refused with
/// [`SelectError::UniqueInsufficient`] rather than minting change ranges.
/// (Core's wallet does split ranges — a deliberate stricter choice: the
/// sum and range rules of `checkAssetsOutputs` hold either way.)
pub fn select_asset(
    coins: &[AssetCoin],
    asset_id: &str,
    target: i64,
    change: Option<u32>,
) -> Result<AssetSelection, SelectError> {
    if target <= 0 {
        return Err(SelectError::InvalidTarget { target });
    }
    let mine: Vec<AssetCoin> = coins
        .iter()
        .filter(|c| c.is_selectable() && c.asset_id == asset_id)
        .cloned()
        .collect();
    if mine.is_empty() {
        return Err(SelectError::NoCoins {
            asset_id: asset_id.to_string(),
        });
    }
    if mine.iter().any(|c| c.is_unique) {
        select_asset_unique(mine, asset_id, target, change)
    } else {
        select_asset_fungible(mine, asset_id, target, change)
    }
}

/// Largest-first cover of `target`; the surplus becomes asset change.
fn select_asset_fungible(
    mut coins: Vec<AssetCoin>,
    asset_id: &str,
    target: i64,
    change: Option<u32>,
) -> Result<AssetSelection, SelectError> {
    let available: i64 = coins.iter().map(|c| c.amount).sum();
    if available < target {
        return Err(SelectError::AssetInsufficient {
            asset_id: asset_id.to_string(),
            required: target,
            available,
        });
    }
    coins.sort_by_key(|c| Reverse(c.amount));
    let mut picked: Vec<AssetCoin> = Vec::new();
    let mut sum = 0i64;
    for coin in coins {
        if sum >= target {
            break;
        }
        let amount = coin.amount;
        picked.push(coin);
        sum += amount;
    }
    let excess = sum - target;
    match change {
        Some(idx) => Ok(AssetSelection {
            coins: picked,
            inputs_amount: sum,
            change_amount: excess,
            change_index: (excess > 0).then_some(idx),
        }),
        None => {
            if excess > 0 {
                return Err(SelectError::OvershootWithoutChange {
                    excess_sat: excess as u64,
                });
            }
            Ok(AssetSelection {
                coins: picked,
                inputs_amount: sum,
                change_amount: 0,
                change_index: None,
            })
        }
    }
}

/// Exact subset-sum of unique-id counts to `target / ASSET_COIN`.
fn select_asset_unique(
    coins: Vec<AssetCoin>,
    asset_id: &str,
    target: i64,
    change: Option<u32>,
) -> Result<AssetSelection, SelectError> {
    if target % ASSET_COIN != 0 || target / ASSET_COIN <= 0 {
        return Err(SelectError::InvalidTarget { target });
    }
    let need = (target / ASSET_COIN) as usize;
    let available: i64 = coins.iter().map(|c| c.unique_count()).sum();
    // Dynamic programming over id counts: `dp[s]` records the coin that
    // first reached sum `s` (its predecessor is `dp[s - count]`, or the
    // coin alone when `s == count`). Counts larger than `need` can never
    // join an exact match — a coin's range is not split.
    let counts: Vec<usize> = coins.iter().map(|c| c.unique_count() as usize).collect();
    let mut dp: Vec<Option<usize>> = vec![None; need + 1];
    for (i, &count) in counts.iter().enumerate() {
        if count == 0 || count > need {
            continue;
        }
        for s in (count..=need).rev() {
            if dp[s].is_none() && (s == count || dp[s - count].is_some()) {
                dp[s] = Some(i);
            }
        }
    }
    let Some(lead) = dp[need] else {
        return Err(SelectError::UniqueInsufficient {
            asset_id: asset_id.to_string(),
            target,
            available,
        });
    };
    let mut picked: Vec<AssetCoin> = Vec::new();
    // Walk the recorded chain back to zero. `lead` is the coin that
    // completed `need`; its predecessor (if any) is `dp[need - count]` —
    // connected by construction, because `dp[s]` was only ever set from a
    // reachable `s - count` (or `s == count`, the zero base).
    let mut s = need;
    let mut i = lead;
    loop {
        let count = counts[i];
        picked.push(coins[i].clone());
        if s == count {
            break; // this coin starts the chain at zero
        }
        s -= count;
        let Some(next) = dp[s] else {
            // Unreachable by construction; never panic in library code
            // (AGENTS.md rule 5) — report the selection as unsatisfiable.
            return Err(SelectError::UniqueInsufficient {
                asset_id: asset_id.to_string(),
                target,
                available,
            });
        };
        i = next;
    }
    picked.sort_by_key(|c| c.unique_id.unwrap_or(0));
    let sum: i64 = picked.iter().map(|c| c.amount).sum();
    debug_assert_eq!(sum, target, "exact match by construction");
    let _ = change; // unique sends are exact — there is no change output
    Ok(AssetSelection {
        coins: picked,
        inputs_amount: sum,
        change_amount: 0,
        change_index: None,
    })
}

/// Combine adjacent unique id-ranges — a port of Core's
/// `combineUniqueIdPairs` (src/assets/assets.cpp @458a069): repeatedly
/// merge two ranges when one's start equals the other's end, until a fixed
/// point. `checkAssetsOutputs` compares the COMBINED input and output
/// ranges, so `[5,7)` + `[7,9)` ≡ `[5,9)`.
pub fn combine_unique_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut changed = true;
    while changed {
        changed = false;
        let mut tmp = std::mem::take(&mut ranges);
        let mut next: Vec<(u64, u64)> = Vec::new();
        while let Some(entry) = tmp.pop() {
            if merge_range_entry(entry, &mut next) {
                changed = true;
            } else {
                next.push(entry);
            }
        }
        ranges = next;
    }
    ranges
}

/// One pass of the merge: fold `entry` into `ranges` when it touches an
/// existing range (Core `combineEntry`).
fn merge_range_entry(entry: (u64, u64), ranges: &mut [(u64, u64)]) -> bool {
    for r in ranges.iter_mut() {
        if r.0 == entry.1 {
            r.0 = entry.0;
            return true;
        }
        if r.1 == entry.0 {
            r.1 = entry.1;
            return true;
        }
    }
    false
}
