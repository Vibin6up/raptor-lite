//! Coin selection, fees, change and dust (P3-B2; PLAN §6.5, spec 12 §3.12).
//!
//! [`select`] picks spendable coins to fund a payment of `target` satoshi:
//!
//! 1. **Branch-and-bound** — a budget-bounded exhaustive search for an
//!    *exact* subset whose sum is `target + fee` with no change output.
//!    With change allowed, a coin worth no more than its own input fee at
//!    the rate never joins it, and the match is kept only when its actual
//!    fee is no higher than the largest-first pick's (Addendum-1 A).
//! 2. **Largest-first** — take coins from the largest down until the sum
//!    covers `target + fee` of the ONE-output tx (finding 029 item 5); the
//!    surplus becomes change when that change is ≥ dust after paying for
//!    its own output, else it is dropped into the fee.
//!
//! [`select_fee_included`] accepts an exact subset only when the
//! recipient keeps ≥ dust after its fee, and keeps the lower fee of that
//! subset and the largest-first change pick (finding 029 item 3,
//! Addendum-1 B).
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
//! Fees (spec 12): presets [`FeeRate::MINIMUM`] (the min relay floor,
//! 1,000 sat/kB — the default) and [`FeeRate::PRIORITY`] (double it,
//! 2,000; P6-V06, the owner, 11-22); custom rates via [`FeeRate::custom`] are
//! floored at the min relay (1,000 sat/kB) and capped at
//! [`FeeRate::MAX_CUSTOM`] (1,000 sat/vB, P6-V37). The limits live here
//! once (finding 068 item 2): [`FeeRate::MIN_SAT_PER_VB`],
//! [`FeeRate::MAX_SAT_PER_VB`] and [`DUST_P2PKH`]; rl-core re-exports
//! them for the GUI and the CLI. The
//! sat/vB ↔ sat/kB (×1,000) conversion happens in exactly one place:
//! [`fee_for_size`].
//!
//! Sizes (P6-V03, findings 025/026/029): ONE sizing function, [`tx_size`],
//! for every draft path. Each [`Coin`] carries its real input size — 148 B
//! for a compressed key, 180 B ([`INPUT_SIZE_P2PKH_UNCOMPRESSED`]) for an
//! uncompressed imported key — and the input/output counts take their real
//! compact-size prefix (3 bytes from 253). No selection is ever returned
//! at [`MAX_STANDARD_TX_SIZE`] (100,000 bytes) or more: the selectors
//! refuse with the typed [`SelectError::TxTooLarge`].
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

/// Size in bytes of one P2PKH input spent by a COMPRESSED key (PLAN §6.5):
/// outpoint 36 + scriptSig length 1 + scriptSig 107 (a 72-byte signature
/// push + a 33-byte key push) + sequence 4.
pub const INPUT_SIZE_P2PKH: usize = 148;

/// Size in bytes of one P2PKH input spent by an UNCOMPRESSED key (finding
/// 025; P4F-4): the key push is 65 bytes, not 33 — `148 + 32 = 180`. Old
/// wallets imported through a WIF key or a `dumpwallet` file can hold such
/// keys; derived (BIP32) keys are always compressed.
pub const INPUT_SIZE_P2PKH_UNCOMPRESSED: usize = INPUT_SIZE_P2PKH + 32;

/// Size in bytes of one P2PKH output (PLAN §6.5).
pub const OUTPUT_SIZE_P2PKH: usize = 34;

/// Fixed per-tx overhead with one-byte counts: version 4 + input count 1 +
/// output count 1 + locktime 4 (PLAN §6.5). [`tx_size`] widens the counts
/// to their real compact-size prefix (3 bytes from 253; finding 029).
pub const TX_OVERHEAD: usize = 10;

/// Core's standard size limit (core-src `policy/policy.h:25`
/// `MAX_STANDARD_TX_SIZE = 100000`): `IsStandardTx` refuses a transaction
/// of `sz >= MAX_STANDARD_TX_SIZE` serialized bytes (`policy.cpp:72`), so
/// no node relays or mines it (finding 026). A size is acceptable only
/// when [`fits_standard`].
pub const MAX_STANDARD_TX_SIZE: usize = 100_000;

/// P2PKH dust threshold at the dust relay fee (3,000 sat/kB, spec 12):
/// the cost of creating the output (34 B) plus the cost of spending it
/// again (148 B) — `(34 + 148) × 3,000 / 1,000 = 546` sat.
pub const DUST_P2PKH: u64 =
    ((INPUT_SIZE_P2PKH + OUTPUT_SIZE_P2PKH) as u64) * FeeRate::DUST_RELAY / 1_000;

/// P6-X81 (dust): the largest incoming payment that the existing uneconomic
/// rule rejects at the wallet's default rate — `consolidate::is_economic(v,
/// INPUT_SIZE_P2PKH, FeeRate::MINIMUM)` fails, i.e. a payment of at most the
/// fee its own 148-byte input costs at 1 sat/vB (`= 148` sat). This is that
/// rule evaluated once, not a new threshold: a payment of at most this many
/// sats cannot pay for moving itself, so the ledger books it frozen
/// ([`crate::ledger::FLAG_FROZEN`]) and sends and the default consolidation
/// never move it on its own.
pub const DUST_LIMIT_SATS: u64 = (INPUT_SIZE_P2PKH as u64) * FeeRate::MINIMUM.sat_per_kb() / 1_000;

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

    /// Minimum preset — the default (P6-V06, finding 004, the owner, 11-22):
    /// exactly the min relay floor, 1,000 sat/kB = 1 sat/vB (PLAN §6.5).
    pub const MINIMUM: FeeRate = FeeRate(Self::MIN_RELAY);

    /// Priority preset: double the min relay floor, 2,000 sat/kB = 2 sat/vB
    /// (P6-V06; PLAN §6.5). Derived, so "double the minimum" holds if the
    /// floor ever moves.
    pub const PRIORITY: FeeRate = FeeRate(2 * Self::MIN_RELAY);

    /// The old name of [`FeeRate::MINIMUM`] (the same 1,000 sat/kB). Kept,
    /// hidden, only for the input-consolidation code (rl-core
    /// `consolidate/`, cards V24b/V25 in flight) that still names it; not a
    /// preset of its own — use [`FeeRate::MINIMUM`].
    #[doc(hidden)]
    pub const ECONOMY: FeeRate = Self::MINIMUM;

    /// The ceiling for a custom rate: 1,000,000 sat/kB = 1,000 sat/vB, the
    /// limit every caller already applies (rl-core
    /// `MAX_FEE_RATE_SAT_PER_VB`, the GUI form, rl-cli). Held here too
    /// (P6-V37, Addendum-1 item 7) so no lower layer is ever handed a
    /// larger rate, and `size × rate` stays far from `u64` overflow.
    pub const MAX_CUSTOM: u64 = 1_000_000;

    /// The lowest rate a caller may ask for, in sat/vB: the min relay floor
    /// (1). The one definition of the custom range's low end (finding 068
    /// item 2) — rl-core re-exports it for the GUI and the CLI.
    pub const MIN_SAT_PER_VB: u32 = (Self::MIN_RELAY / 1_000) as u32;

    /// The highest rate a caller may ask for, in sat/vB: [`Self::MAX_CUSTOM`]
    /// (1,000; P6-F005's hard ceiling). The one definition of the custom
    /// range's high end (finding 068 item 2).
    pub const MAX_SAT_PER_VB: u32 = (Self::MAX_CUSTOM / 1_000) as u32;

    /// Custom rate in sat/kB; must be at least [`FeeRate::MIN_RELAY`] and
    /// at most [`FeeRate::MAX_CUSTOM`].
    pub fn custom(sat_per_kb: u64) -> Result<Self, SelectError> {
        if sat_per_kb < Self::MIN_RELAY {
            return Err(SelectError::FeeBelowMinRelay {
                sat_per_kb,
                min_relay: Self::MIN_RELAY,
            });
        }
        if sat_per_kb > Self::MAX_CUSTOM {
            return Err(SelectError::FeeAboveMax {
                sat_per_kb,
                max: Self::MAX_CUSTOM,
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

// ── Sizes ───────────────────────────────────────────────────────────────────

/// The input size of a P2PKH coin spent by a key in this form:
/// [`INPUT_SIZE_P2PKH`] (148) compressed, [`INPUT_SIZE_P2PKH_UNCOMPRESSED`]
/// (180) uncompressed.
#[inline]
pub const fn input_size(compressed: bool) -> usize {
    if compressed {
        INPUT_SIZE_P2PKH
    } else {
        INPUT_SIZE_P2PKH_UNCOMPRESSED
    }
}

/// THE size estimate (P6-V03: one sizing function for every draft path —
/// plain, fee-included, future, asset fee coins, Send all, sweep, and the
/// later input consolidation): version 4 + the input count's compact-size
/// prefix + `input_bytes` (the sum of the inputs' sizes) + the output
/// count's prefix + `output_bytes` + locktime 4. A special-tx payload
/// (type 7) is added by the caller on top. Worst-case 72-byte signatures,
/// so the estimate is never below the signed length.
#[inline]
pub fn tx_size(n_in: usize, input_bytes: usize, n_out: usize, output_bytes: usize) -> usize {
    8usize
        .saturating_add(compact_prefix_len(n_in))
        .saturating_add(input_bytes)
        .saturating_add(compact_prefix_len(n_out))
        .saturating_add(output_bytes)
}

/// Size estimate of a P2PKH-only tx with `n_in` compressed-key inputs and
/// `n_out` outputs: 148 B per input, 34 B per output, 10 B overhead below
/// 253 inputs/outputs (PLAN §6.5) — [`tx_size`] with those sizes.
#[inline]
pub fn p2pkh_tx_size(n_in: usize, n_out: usize) -> usize {
    tx_size(
        n_in,
        n_in.saturating_mul(INPUT_SIZE_P2PKH),
        n_out,
        n_out.saturating_mul(OUTPUT_SIZE_P2PKH),
    )
}

/// Size estimate of a tx spending exactly `coins` (each at its own
/// [`Coin::input_size`]) into `n_out` P2PKH outputs — [`tx_size`].
#[inline]
pub fn coins_tx_size(coins: &[Coin], n_out: usize) -> usize {
    tx_size(
        coins.len(),
        input_bytes(coins),
        n_out,
        n_out.saturating_mul(OUTPUT_SIZE_P2PKH),
    )
}

/// Whether a transaction of `size` serialized bytes is standard: strictly
/// below [`MAX_STANDARD_TX_SIZE`] (Core refuses `size >= 100000`).
#[inline]
pub const fn fits_standard(size: usize) -> bool {
    size < MAX_STANDARD_TX_SIZE
}

/// Length in bytes of the compact-size varint prefix that encodes `n`
/// (Bitcoin varint): 1 byte below 0xFD, 3 up to 0xFFFF, 5 up to
/// 0xFFFF_FFFF, 9 above (finding 029 item 1).
#[inline]
pub fn compact_prefix_len(n: usize) -> usize {
    let n = n as u64;
    if n < 0xfd {
        1
    } else if n <= 0xffff {
        3
    } else if n <= 0xffff_ffff {
        5
    } else {
        9
    }
}

/// Σ of the coins' input sizes.
#[inline]
fn input_bytes(coins: &[Coin]) -> usize {
    coins
        .iter()
        .fold(0usize, |a, c| a.saturating_add(c.input_size))
}

/// The size estimate of `n_in` inputs totalling `in_bytes` into `n_out`
/// P2PKH outputs, plus `extra` payload bytes (0, or a future's payload and
/// its prefix).
#[inline]
fn est_size(n_in: usize, in_bytes: usize, n_out: usize, extra: usize) -> usize {
    tx_size(
        n_in,
        in_bytes,
        n_out,
        n_out.saturating_mul(OUTPUT_SIZE_P2PKH),
    )
    .saturating_add(extra)
}

// ── Coins ───────────────────────────────────────────────────────────────────

/// A coin (unspent output) offered to [`select`]. Mirrors one row of the
/// ledger's `utxos` table: outpoint + amount + tx state + coin flags, plus
/// the size its input will take when spent.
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
    /// The size in bytes of this coin's input when spent (finding 025):
    /// [`INPUT_SIZE_P2PKH`] for a compressed key (the default a ledger row
    /// lifts to — the ledger does not know the key form),
    /// [`INPUT_SIZE_P2PKH_UNCOMPRESSED`] for an uncompressed imported key
    /// (the caller that knows the keys sets it with
    /// [`Coin::with_input_size`]).
    pub input_size: usize,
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

    /// The same coin with its input sized at `input_size` bytes (see
    /// [`input_size`]).
    #[inline]
    #[must_use]
    pub fn with_input_size(mut self, input_size: usize) -> Self {
        self.input_size = input_size;
        self
    }
}

impl From<&UtxoView> for Coin {
    /// Lift one ledger `utxos` row into a [`Coin`] (input sized for a
    /// compressed key; see [`Coin::input_size`]).
    fn from(u: &UtxoView) -> Self {
        Self {
            outpoint: OutPoint {
                txid: u.txid,
                vout: u.vout,
            },
            amount_sat: u.amount_sat,
            status: u.status,
            flags: u.flags,
            input_size: INPUT_SIZE_P2PKH,
        }
    }
}

// ── Result and error ────────────────────────────────────────────────────────

/// The result of [`select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// The selected coins (all spendable), in input order — largest first,
    /// after the forced coins of a `*_forced` selector (P6-X78), which come
    /// first in their given order.
    pub coins: Vec<Coin>,
    /// Total input value in satoshi.
    pub inputs_sat: u64,
    /// Estimated fee in satoshi, [`fee_for_size`] on `size_bytes`: the tx
    /// that will actually be built — `coins.len()` inputs, one output when
    /// `change_sat == 0`, two otherwise.
    pub fee_sat: u64,
    /// Estimated size in bytes of that tx (always below
    /// [`MAX_STANDARD_TX_SIZE`]).
    pub size_bytes: usize,
    /// Change in satoshi: the surplus over `target + fee_sat`. 0 means no
    /// change output — either an exact match, or a sub-dust surplus that
    /// was dropped into the fee (see `dropped_change_sat`).
    pub change_sat: u64,
    /// The internal-chain address index the change output goes to — the
    /// caller's `GapPolicy::next_address_index(true)`; `None` when
    /// `change_sat == 0`.
    pub change_index: Option<u32>,
    /// What the miner gets beyond the quoted one-output fee when no change
    /// output is made: `actual_fee − fee_sat` (finding 029 item 4) — the
    /// surplus a change output could not carry at ≥ [`DUST_P2PKH`] after
    /// paying for its own 34 bytes. 0 for an exact match and whenever a
    /// change output is made.
    pub dropped_change_sat: u64,
}

impl Selection {
    /// The fee the built tx actually pays: `inputs − target − change`.
    /// Equals `fee_sat + dropped_change_sat`.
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
    /// A custom fee rate above [`FeeRate::MAX_CUSTOM`] (P6-V37,
    /// Addendum-1 item 7). Every caller refuses such a rate first; this is
    /// the lower layer's own guard.
    #[error("fee rate {sat_per_kb} sat/kB is above the max ({max} sat/kB = 1,000 sat/vB)")]
    FeeAboveMax {
        /// The rejected rate in sat/kB.
        sat_per_kb: u64,
        /// The ceiling, for the message.
        max: u64,
    },
    /// A fee-included send of a total of 0 sat (P6-V37, Addendum-1 B):
    /// there is nothing to pay, so no selection is made.
    #[error("nothing to send: the fee-included total is 0 sat")]
    ZeroTotal,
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
    /// The funds are there, but spending them needs so many inputs that
    /// the transaction would reach [`MAX_STANDARD_TX_SIZE`] (finding 026):
    /// no node would relay it. `coins` is how many inputs it would need.
    #[error(
        "too many coins for one transaction: {coins} inputs would make it 100,000 bytes or more (the standard limit)"
    )]
    TxTooLarge {
        /// How many coins the transaction would have to spend.
        coins: usize,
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
    /// minting change ranges. Both numbers are id counts (P6-V36,
    /// Addendum C: one id is [`ASSET_COIN`] base units).
    #[error("no exact unique-id match for {asset_id}: need {target} ids, {available} held")]
    UniqueInsufficient {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The requested number of ids.
        target: i64,
        /// Total id count of the selectable unique coins.
        available: i64,
    },
}

/// A selection under the standard size limit, else the typed
/// [`SelectError::TxTooLarge`] naming its input count (finding 026).
fn fit(sel: Selection) -> Result<Selection, SelectError> {
    if fits_standard(sel.size_bytes) {
        Ok(sel)
    } else {
        Err(SelectError::TxTooLarge {
            coins: sel.coins.len(),
        })
    }
}

/// The spendable coins in the deterministic selection order: largest
/// first, then txid, then vout.
fn sorted_spendable(coins: &[Coin]) -> Vec<Coin> {
    let mut spendable: Vec<Coin> = coins.iter().filter(|c| c.is_spendable()).cloned().collect();
    spendable.sort_by(|a, b| {
        b.amount_sat
            .cmp(&a.amount_sat)
            .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
            .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
    });
    spendable
}

/// P6-X78: the forced coins first — each once (by outpoint), in their
/// given order — then the other spendable coins of `coins` in the
/// [`sorted_spendable`] order; and how many forced coins lead. A forced
/// coin that is not spendable ([`Coin::is_spendable`]) can never be an
/// input: `InsufficientFunds` (`required` = `target`, `available` = the
/// spendable total), never a selection without it.
fn ordered(
    coins: &[Coin],
    forced: &[Coin],
    target: u64,
) -> Result<(Vec<Coin>, usize), SelectError> {
    let mut lead: Vec<Coin> = Vec::with_capacity(forced.len());
    for c in forced {
        if !lead.iter().any(|l| l.outpoint == c.outpoint) {
            lead.push(c.clone());
        }
    }
    if lead.iter().any(|c| !c.is_spendable()) {
        let available = coins
            .iter()
            .filter(|c| c.is_spendable())
            .fold(0u64, |a, c| a.saturating_add(c.amount_sat));
        return Err(SelectError::InsufficientFunds {
            required: target,
            available,
        });
    }
    let nf = lead.len();
    let rest: Vec<Coin> = coins
        .iter()
        .filter(|c| !lead.iter().any(|l| l.outpoint == c.outpoint))
        .cloned()
        .collect();
    lead.extend(sorted_spendable(&rest));
    Ok((lead, nf))
}

// ── Selection ───────────────────────────────────────────────────────────────

/// Select coins to fund a payment of `target` satoshi at `fee_rate`.
///
/// `change` is the internal-chain address index the change output goes to
/// (the caller's `GapPolicy::next_address_index(true)`); `None` disables
/// change outputs. Excluded coins (see [`Coin::is_spendable`]) are ignored.
///
/// Branch-and-bound runs first — it finds an exact match (no change) when
/// one exists, leaving out coins worth no more than their own input fee
/// when change is allowed; largest-first takes the fewest coins that pay
/// the one-output fee and routes the surplus to change when that change
/// is ≥ dust after its own output's fee, else leaves it to the miner
/// (finding 029 items 4-5). With change allowed an exact match is kept
/// only when its actual fee is no higher than largest-first's
/// (Addendum-1 A); with change disabled it wins. Insufficient funds report
/// [`SelectError::InsufficientFunds`] with `required` and `available`
/// counting spendable coins only; a selection that would reach
/// [`MAX_STANDARD_TX_SIZE`] is [`SelectError::TxTooLarge`].
pub fn select(
    coins: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    select_impl(coins, &[], target, fee_rate, change, 0)
}

/// [`select`] with every coin of `forced` spent (P6-X78: for 48 h after a
/// send the network refused, a new send spends a coin of it, so a retry
/// can only conflict with it). The forced coins lead the inputs, each
/// once; the search then adds what it needs from the other coins by the
/// same rules — an exact match around the forced coins, else the fewest
/// largest-first coins after them (none when the forced coins cover the
/// payment alone). A forced coin need not be in `coins`; one that is not
/// spendable is refused (`InsufficientFunds`), never dropped. An empty
/// `forced` is exactly [`select`].
pub fn select_forced(
    coins: &[Coin],
    forced: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    select_impl(coins, forced, target, fee_rate, change, 0)
}

/// Spend EVERY one of `coins`, in the given order — no choice made
/// (P6-V06, the "Send again at Priority" re-draft: it must spend exactly
/// the refused transaction's inputs, so at most one of the two can ever
/// confirm). The surplus over `target` and the fee at `fee_rate` goes to
/// change, or to the miner when the change would be dust — the same rule
/// [`select`] applies to its pick. Refusals: an excluded coin
/// ([`Coin::is_spendable`]) or a sum short of `target` plus the fee is
/// [`SelectError::InsufficientFunds`] (nothing is dropped or added to make
/// it fit); a transaction at [`MAX_STANDARD_TX_SIZE`] or more is
/// [`SelectError::TxTooLarge`].
pub fn select_all(
    coins: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    if coins.is_empty() || coins.iter().any(|c| !c.is_spendable()) {
        let available = coins
            .iter()
            .filter(|c| c.is_spendable())
            .fold(0u64, |a, c| a.saturating_add(c.amount_sat));
        return Err(SelectError::InsufficientFunds {
            required: target,
            available,
        });
    }
    let sum = coins
        .iter()
        .fold(0u64, |a, c| a.saturating_add(c.amount_sat));
    let bytes = input_bytes(coins);
    fit(settle(
        coins.to_vec(),
        sum,
        bytes,
        target,
        fee_rate,
        change,
        0,
    )?)
}

/// Select coins to fund a type-7 future (spec 05 §3.5, spec 04 §3.5).
///
/// `target` is the *total* funding requirement — the payment amount **plus**
/// the futures fee in satoshi (`fee × COIN`, the value the caller read from
/// spork 22 — the wallet cannot read sporks itself). The miner fee on top
/// is sized on the full tx, i.e. the P2PKH size **plus** the serialized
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
    select_future_forced(coins, &[], target, fee_rate, change, payload_len)
}

/// [`select_future`] with every coin of `forced` spent — the rules of
/// [`select_forced`] (P6-X78). An empty `forced` is exactly
/// [`select_future`].
pub fn select_future_forced(
    coins: &[Coin],
    forced: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
    payload_len: usize,
) -> Result<Selection, SelectError> {
    let extra = payload_len.saturating_add(compact_prefix_len(payload_len));
    select_impl(coins, forced, target, fee_rate, change, extra)
}

/// Select coins to fund a fee-included send (P6-M4b): `total` is the TOTAL
/// sent — the payment plus the miner fee — and the fee comes out of the
/// recipient's output (the recipient gets `total − fee`), so exactly
/// `total` leaves the wallet and the change (`inputs − total`) comes back.
/// Selection therefore covers `total` itself — never `total + fee`:
///
///   * `total == 0` → [`SelectError::ZeroTotal`] (Addendum-1 B);
///   * branch-and-bound first: a subset summing EXACTLY to `total` (no fee
///     term — with no change output the fee is paid entirely out of the
///     recipient output, `inputs = total`); the fee is then sized for that
///     subset's one-output tx, and the subset counts only when the
///     recipient keeps at least [`DUST_P2PKH`] after it (finding 029 item
///     3). When the search did not run (more than 4,096 coins, or its node
///     budget ran out) it is not read as "no match": taking every coin is
///     tried directly (finding 029 item 2), under the same dust rule;
///   * the largest-first change pick takes coins until the surplus over
///     `total` reaches [`DUST_P2PKH`]: the change output carries
///     `inputs − total`, the fee is sized for the final two-output tx and
///     comes out of the recipient output, and `inputs − change = total`.
///     When both exist, the lower fee wins; a tie keeps the exact match
///     (Addendum-1 B);
///   * no prefix reaching `total + dust` exists (and no exact match that
///     pays was found) → [`SelectError::InsufficientFunds`] with
///     `required` `total + dust`: a sub-dust surplus cannot be absorbed
///     into the fee, because the typed total must be what leaves the
///     wallet;
///   * a selection at [`MAX_STANDARD_TX_SIZE`] or more →
///     [`SelectError::TxTooLarge`] (an exact match that is too large wins
///     over "insufficient funds": the funds are there).
///
/// `change` has the same meaning as for [`select`] (the internal-chain
/// address index the change output goes to; `None` disables change
/// outputs — then only an exact match can succeed, and any surplus is
/// refused as [`SelectError::OvershootWithoutChange`]). Same errors as
/// [`select`], plus [`SelectError::ZeroTotal`]. The caller still refuses a
/// recipient share (`total − fee`) below dust — an exact match already
/// leaves at least [`DUST_P2PKH`], the change pick is not checked here
/// (this function does not know the recipient script's dust threshold).
pub fn select_fee_included(
    coins: &[Coin],
    total: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    select_fee_included_forced(coins, &[], total, fee_rate, change)
}

/// [`select_fee_included`] with every coin of `forced` spent — the rules
/// of [`select_forced`] (P6-X78): the exact search keeps the forced coins
/// in every subset it tries, and the change pick takes them first. An
/// empty `forced` is exactly [`select_fee_included`].
pub fn select_fee_included_forced(
    coins: &[Coin],
    forced: &[Coin],
    total: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
) -> Result<Selection, SelectError> {
    // Addendum-1 B: a total of 0 has nothing to pay (the zero-rate search
    // used to match the empty set).
    if total == 0 {
        return Err(SelectError::ZeroTotal);
    }
    let (spendable, nf) = ordered(coins, forced, total)?;

    // Exact match (no change): a subset summing exactly to `total`. The
    // search runs at a zero fee rate so the required sum is `total`
    // itself — the fee rides on top, paid from the recipient output, so
    // adding an input must not raise the requirement (a constant
    // requirement only prunes tighter, never looser). A subset counts only
    // when the recipient keeps ≥ dust after its fee (finding 029 item 3).
    let pays = |fee: u64| total.saturating_sub(fee) >= DUST_P2PKH;
    let exact_coins: Option<Vec<Coin>> =
        match branch_and_bound(&spendable, nf, total, FeeRate(0), 0, false, Some(fee_rate)) {
            Bnb::Found(sel) => Some(sel.coins),
            Bnb::NoMatch => None,
            // Finding 029 item 2: a skipped search is not "no exact match" —
            // try the one exact subset that needs no search: every coin.
            Bnb::NotSearched => {
                let sum = spendable
                    .iter()
                    .fold(0u64, |a, c| a.saturating_add(c.amount_sat));
                (sum == total).then(|| spendable.clone())
            }
        };
    // An exact match that is too large: the funds are there, so a later
    // shortfall reports the size limit, not "insufficient funds" (checked
    // before the dust rule, which a too-large match fails anyway).
    let mut oversize_exact: Option<usize> = None;
    let mut exact: Option<Selection> = None;
    if let Some(sel_coins) = exact_coins {
        let size = coins_tx_size(&sel_coins, 1);
        let fee = fee_for_size(fee_rate, size);
        if !fits_standard(size) {
            oversize_exact = Some(sel_coins.len());
        } else if pays(fee) {
            exact = Some(Selection {
                inputs_sat: total,
                coins: sel_coins,
                fee_sat: fee,
                size_bytes: size,
                change_sat: 0,
                change_index: None,
                dropped_change_sat: 0,
            });
        }
    }
    let refuse = |e: SelectError| match oversize_exact {
        Some(coins) => SelectError::TxTooLarge { coins },
        None => e,
    };

    // Two outputs (payment + change): the smallest prefix whose surplus
    // over `total` reaches dust — the change output is legal from there,
    // and `inputs − change = total` no matter how large the surplus is.
    if let Some(idx) = change {
        let (k, sum) = prefix_surplus(&spendable, nf, total, DUST_P2PKH);
        if sum >= total.saturating_add(DUST_P2PKH) {
            let size = coins_tx_size(&spendable[..k], 2);
            let with_change = Selection {
                coins: spendable[..k].to_vec(),
                inputs_sat: sum,
                fee_sat: fee_for_size(fee_rate, size),
                size_bytes: size,
                change_sat: sum - total,
                change_index: Some(idx),
                dropped_change_sat: 0,
            };
            // Addendum-1 B: the exact match only when its fee is no higher
            // (a tie keeps it: no change output); the recipient pays the
            // fee, so the lower fee is what they get more of.
            return match exact {
                Some(ex)
                    if ex.fee_sat <= with_change.fee_sat
                        || !fits_standard(with_change.size_bytes) =>
                {
                    Ok(ex)
                }
                _ => fit(with_change),
            };
        }
        if let Some(ex) = exact {
            return Ok(ex);
        }
        // No exact match that pays and no legal change output: a real
        // shortfall. `required` is the minimum feasible total (an exact
        // match was already searched for — it needs exactly `total` and a
        // fee that leaves the recipient dust; a change send needs `total
        // + dust`).
        return Err(refuse(SelectError::InsufficientFunds {
            required: total.saturating_add(DUST_P2PKH),
            available: sum,
        }));
    }

    // Change disabled: only an exact match succeeds (already searched for
    // above). Any surplus — dust or not — has nowhere to go: absorbing it
    // into the fee would make more than the typed total leave the wallet.
    if let Some(ex) = exact {
        return Ok(ex);
    }
    let (_k, sum) = prefix_surplus(&spendable, nf, total, 1);
    if sum <= total {
        // Short of the total; or every coin together is exactly the total
        // but its fee leaves the recipient under dust (no exact match
        // pays), reported at the change path's minimum, `total + dust`.
        return Err(refuse(SelectError::InsufficientFunds {
            required: if sum < total {
                total
            } else {
                total.saturating_add(DUST_P2PKH)
            },
            available: sum,
        }));
    }
    Err(refuse(SelectError::OvershootWithoutChange {
        excess_sat: sum - total,
    }))
}

/// The largest-first prefix whose surplus over `total` reaches
/// `surplus_min` (or all spendable coins taken): the count and the sum.
/// The first `k0` coins (the forced coins, P6-X78) are always taken.
fn prefix_surplus(spendable: &[Coin], k0: usize, total: u64, surplus_min: u64) -> (usize, u64) {
    let mut sum: u64 = 0;
    let mut k = 0usize;
    while k < spendable.len() && (k < k0 || sum.saturating_sub(total) < surplus_min) {
        sum = sum.saturating_add(spendable[k].amount_sat);
        k += 1;
    }
    (k, sum)
}

/// Shared core of [`select`] and [`select_future`]: `extra` is the number
/// of payload bytes (plus their varint prefix) added to every tx-size
/// estimate, so the fee covers them. `forced` (P6-X78) leads every
/// selection ([`ordered`]); empty for the plain selectors.
fn select_impl(
    coins: &[Coin],
    forced: &[Coin],
    target: u64,
    fee_rate: FeeRate,
    change: Option<u32>,
    extra: usize,
) -> Result<Selection, SelectError> {
    let (spendable, nf) = ordered(coins, forced, target)?;

    // An exact match over the size limit falls back to largest-first
    // (fewer, larger coins); if that cannot pay either, the refusal is the
    // size limit — the funds are there. With change allowed, coins worth
    // no more than their own input fee stay out of the exact search
    // (Addendum-1 A rule 1). With change disabled every coin may join: the
    // exact match is then the only way to place a surplus of dust or more.
    let mut oversize_exact: Option<usize> = None;
    let exact = match branch_and_bound(
        &spendable,
        nf,
        target,
        fee_rate,
        extra,
        change.is_some(),
        None,
    ) {
        Bnb::Found(sel) if fits_standard(sel.size_bytes) => Some(sel),
        Bnb::Found(sel) => {
            oversize_exact = Some(sel.coins.len());
            None
        }
        Bnb::NoMatch | Bnb::NotSearched => None,
    };
    if change.is_none()
        && let Some(sel) = exact
    {
        return Ok(sel);
    }
    let lf = match largest_first(&spendable, nf, target, fee_rate, change, extra) {
        Ok(sel) => fit(sel),
        Err(e) => Err(match oversize_exact {
            Some(coins) => SelectError::TxTooLarge { coins },
            None => e,
        }),
    };
    // Addendum-1 A rule 2: an exact match is kept only when it costs no
    // more than largest-first plus change — the lower actual fee wins; a
    // tie keeps the exact match (no change output).
    match (exact, lf) {
        (Some(ex), Ok(lf)) if lf.actual_fee(target) < ex.actual_fee(target) => Ok(lf),
        (Some(ex), _) => Ok(ex),
        (None, lf) => lf,
    }
}

/// Node budget for the branch-and-bound search; beyond it the search aborts
/// and the largest-first fallback decides deterministically.
const BB_NODE_BUDGET: u64 = 4_000_000;

/// Coin-count guard: above this the search is skipped (its recursion depth
/// tracks the coin count). 2^21 − 1 ≈ 2.1 M nodes, so the budget always
/// covers an exhaustive search of ≤ 20 coins.
const BB_MAX_COINS: usize = 4_096;

/// `target` plus the fee of a no-change (single-output) tx of `n_in`
/// inputs totalling `in_bytes` and `extra` payload bytes — what a
/// branch-and-bound subset must reach exactly.
fn required_no_change(
    target: u64,
    rate: FeeRate,
    n_in: usize,
    in_bytes: usize,
    extra: usize,
) -> u64 {
    target.saturating_add(fee_for_size(rate, est_size(n_in, in_bytes, 1, extra)))
}

/// The three outcomes of [`branch_and_bound`] (finding 029 item 2): a
/// skipped search is not "no exact match".
enum Bnb {
    /// An exact subset (no change).
    Found(Selection),
    /// The search ran to the end: no exact subset exists.
    NoMatch,
    /// The search did not run to the end — more than [`BB_MAX_COINS`]
    /// coins, or the [`BB_NODE_BUDGET`] ran out — so nothing is known.
    NotSearched,
}

/// Branch-and-bound over `coins` (largest first): find a subset whose sum is
/// exactly `target + fee` (no change), the fee sized on the subset's real
/// input sizes.
///
/// `economic_only` leaves out every coin worth no more than the fee of its
/// own input at `rate` ([`consolidate::is_economic`], Addendum-1 A rule
/// 1): such a coin only lands the sum by paying the miner more than it
/// holds. `recipient_rate` marks a fee-included search (the fee comes out
/// of `target`, P6-M4b): a subset is accepted only when `target` minus
/// its one-output fee at that rate stays ≥ [`DUST_P2PKH`] (finding 029
/// item 3), so a first match that cannot pay never hides one that can.
///
/// The first `nf` coins (P6-X78's forced coins) are in every subset: the
/// search starts with them taken and decides only on the rest, and the
/// economic filter never leaves one out.
fn branch_and_bound(
    coins: &[Coin],
    nf: usize,
    target: u64,
    rate: FeeRate,
    extra: usize,
    economic_only: bool,
    recipient_rate: Option<FeeRate>,
) -> Bnb {
    let economic = |c: &Coin| consolidate::is_economic(c.amount_sat, c.input_size, rate);
    let nf = nf.min(coins.len());
    let kept: Vec<Coin>;
    let coins = if economic_only && !coins[nf..].iter().all(economic) {
        kept = coins[..nf]
            .iter()
            .chain(coins[nf..].iter().filter(|c| economic(c)))
            .cloned()
            .collect();
        &kept[..]
    } else {
        coins
    };
    let n = coins.len();
    if n == 0 {
        return Bnb::NoMatch;
    }
    if n > BB_MAX_COINS {
        return Bnb::NotSearched;
    }

    // Suffix sums and, for each suffix, the maximum by which the
    // (sum − required) gap can still shrink: adding one input raises the
    // required fee by at most `delta_max`, so a coin shrinks the gap by at
    // most `delta_max − amount` (small coins can claw back an overshoot,
    // large ones widen it). `delta_max` uses the LARGEST input size
    // present (180 for an uncompressed key, finding 025) plus the 2-byte
    // step of the input-count prefix at 253 inputs (finding 029), + 1 for
    // the fee's truncation.
    let max_in = coins.iter().map(|c| c.input_size).max().unwrap_or(0);
    let delta_max = (max_in as u64).saturating_add(2) * rate.sat_per_kb() / 1_000 + 1;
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
        recipient_rate,
        budget: BB_NODE_BUDGET,
        aborted: false,
        chosen: (0..nf).collect(),
        found: None,
    };
    let lead = &coins[..nf];
    state.dfs(
        nf,
        lead.iter()
            .fold(0u64, |a, c| a.saturating_add(c.amount_sat)),
        nf,
        input_bytes(lead),
    );
    if state.aborted {
        return Bnb::NotSearched;
    }
    let Some(idx) = state.found else {
        return Bnb::NoMatch;
    };

    let sel_coins: Vec<Coin> = idx.iter().map(|&i| coins[i].clone()).collect();
    let inputs: u64 = sel_coins.iter().map(|c| c.amount_sat).sum();
    let size = est_size(sel_coins.len(), input_bytes(&sel_coins), 1, extra);
    Bnb::Found(Selection {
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
    /// Fee-included search: the rate of the fee the recipient pays out of
    /// `target` (see [`branch_and_bound`]).
    recipient_rate: Option<FeeRate>,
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
    /// to decide on, `sum`/`n_in`/`in_bytes` the running selection. Prunes:
    /// a subtree that cannot reach the requirement even using everything
    /// left, an overshoot that nothing left can claw back (see `shrink`),
    /// and, in a fee-included search, a selection whose fee already leaves
    /// the recipient under dust.
    fn dfs(&mut self, i: usize, sum: u64, n_in: usize, in_bytes: usize) {
        if self.found.is_some() || self.aborted {
            return;
        }
        self.budget -= 1;
        if self.budget == 0 {
            self.aborted = true;
            return;
        }

        // Fee-included (finding 029 item 3): the recipient keeps `target`
        // minus the one-output fee. Under dust here means under dust for
        // every larger subset too (each input only adds fee): never
        // accepted, and the subtree is pruned.
        if let Some(r) = self.recipient_rate
            && self
                .target
                .saturating_sub(fee_for_size(r, est_size(n_in, in_bytes, 1, self.extra)))
                < DUST_P2PKH
        {
            return;
        }

        let req = required_no_change(self.target, self.rate, n_in, in_bytes, self.extra);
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
            in_bytes.saturating_add(self.coins[i].input_size),
        );
        if self.found.is_none() && !self.aborted {
            self.chosen.pop();
            self.dfs(i + 1, sum, n_in, in_bytes);
        }
    }
}

/// The smallest largest-first prefix whose sum reaches `req(k, in_bytes)`
/// (or every coin taken): `(k, sum, in_bytes)` of that prefix. The first
/// `k0` coins (the forced coins, P6-X78) are always taken.
fn cover(spendable: &[Coin], k0: usize, req: impl Fn(usize, usize) -> u64) -> (usize, u64, usize) {
    let (mut k, mut sum, mut bytes) = (0usize, 0u64, 0usize);
    while k < spendable.len() && (k < k0 || sum < req(k, bytes)) {
        sum = sum.saturating_add(spendable[k].amount_sat);
        bytes = bytes.saturating_add(spendable[k].input_size);
        k += 1;
    }
    (k, sum, bytes)
}

/// Largest-first: the smallest largest-first prefix whose sum covers
/// `target` plus its ONE-output fee, and never a coin more (finding 029
/// item 5). A k-coin prefix holds the most any k coins can, so this is the
/// fewest inputs any paying subset needs. With change allowed, the surplus
/// becomes a change output when it still reaches [`DUST_P2PKH`] after
/// paying for that output's own bytes — i.e. the prefix stops without
/// change when its surplus over the one-output need is under dust plus
/// one output's fee. Otherwise the surplus stays with the miner and
/// `dropped_change_sat` is what the miner gets beyond the quoted fee
/// (`actual_fee − fee_sat`, item 4). With change disabled, a surplus of
/// dust or more has nowhere to go ([`SelectError::OvershootWithoutChange`]).
/// A real shortfall reports `InsufficientFunds` at the one-output
/// requirement of every spendable coin — the minimum. Every size estimate
/// uses the coins' real input sizes and includes `extra` payload bytes (0
/// for [`select`], the `CFutureTx` payload for [`select_future`]). The
/// caller applies the size limit. The first `nf` coins (P6-X78's forced
/// coins) are always in the prefix.
fn largest_first(
    spendable: &[Coin],
    nf: usize,
    target: u64,
    rate: FeeRate,
    change: Option<u32>,
    extra: usize,
) -> Result<Selection, SelectError> {
    let need_for = |k: usize, bytes: usize| {
        target.saturating_add(fee_for_size(rate, est_size(k, bytes, 1, extra)))
    };
    let (k, sum, bytes) = cover(spendable, nf, need_for);
    // Every spendable coin taken and still short: no subset can do better
    // (every prefix fell short, and a subset never exceeds its prefix) —
    // `settle` reports the shortfall.
    settle(
        spendable[..k].to_vec(),
        sum,
        bytes,
        target,
        rate,
        change,
        extra,
    )
}

/// The tail every "these coins, in this order" selection shares
/// ([`largest_first`]'s prefix, [`select_all`]'s given coins): refuse a
/// sum below `target` plus the one-output fee (`InsufficientFunds`), else
/// route the surplus to a change output when it still reaches
/// [`DUST_P2PKH`] after paying for that output's own bytes, else leave it
/// to the miner (`dropped_change_sat`); with change disabled a surplus of
/// dust or more is [`SelectError::OvershootWithoutChange`]. `bytes` is the
/// coins' summed real input size. The caller applies the size limit.
fn settle(
    coins: Vec<Coin>,
    sum: u64,
    bytes: usize,
    target: u64,
    rate: FeeRate,
    change: Option<u32>,
    extra: usize,
) -> Result<Selection, SelectError> {
    let k = coins.len();
    let need = target.saturating_add(fee_for_size(rate, est_size(k, bytes, 1, extra)));
    if sum < need {
        return Err(SelectError::InsufficientFunds {
            required: need,
            available: sum,
        });
    }
    let surplus = sum - need;

    match change {
        Some(idx) => {
            let size = est_size(k, bytes, 2, extra);
            let fee = fee_for_size(rate, size);
            let change_sat = sum.saturating_sub(target).saturating_sub(fee);
            if change_sat >= DUST_P2PKH {
                return Ok(Selection {
                    coins,
                    inputs_sat: sum,
                    fee_sat: fee,
                    size_bytes: size,
                    change_sat,
                    change_index: Some(idx),
                    dropped_change_sat: 0,
                });
            }
        }
        // No exact match (branch-and-bound ran first) and no change
        // address: a surplus of dust or more has nowhere to go.
        None if surplus >= DUST_P2PKH => {
            return Err(SelectError::OvershootWithoutChange {
                excess_sat: surplus,
            });
        }
        None => {}
    }
    // No change output: the surplus (under dust plus one output's fee)
    // stays with the miner.
    let size = est_size(k, bytes, 1, extra);
    Ok(Selection {
        coins,
        inputs_sat: sum,
        fee_sat: fee_for_size(rate, size),
        size_bytes: size,
        change_sat: 0,
        change_index: None,
        dropped_change_sat: surplus,
    })
}

// ── Asset coin selection (spec 06 §3.6) ────────────────────────────────────

/// Base units per whole asset coin — Core's `COIN`. A unique asset's
/// `nAmount` counts its ids as `nAmount / COIN` (spec 06 §3.6: the range is
/// `[uniqueId, uniqueId + nAmount/COIN)`).
pub const ASSET_COIN: i64 = rl_primitives::amount::COIN_I64;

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
    /// and none of the `Immature`, `FutureLocked` or `Frozen` flags is set
    /// — the same rule as [`Coin::is_spendable`] (P6-V36, Addendum D). The
    /// `Asset` flag is required, so an asset coin can never leak into RTM
    /// selection (and [`Coin::is_spendable`] excludes it in the other
    /// direction).
    ///
    /// A type-7 future can lock an asset output, and the ledger flags it
    /// `FutureLocked`; [`crate::ledger::Ledger::selectable_utxos`] hands a
    /// matured lock down with the flag cleared, as for RTM coins, so only a
    /// still-locked coin is refused here. `Immature` (coinbase only) never
    /// meets `Asset` on a valid chain: Core refuses an asset output in a
    /// coinbase (`bad-cb-contains-asset`).
    pub fn is_selectable(&self) -> bool {
        matches!(
            self.status,
            TxStatus::Pending | TxStatus::Instant | TxStatus::Confirmed | TxStatus::Final
        ) && self.flags & FLAG_ASSET != 0
            && self.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_FROZEN) == 0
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
    let need_ids = target / ASSET_COIN;
    let available = coins
        .iter()
        .fold(0i64, |sum, c| sum.saturating_add(c.unique_count()));
    // Both sides in ids (Addendum C).
    let insufficient = || SelectError::UniqueInsufficient {
        asset_id: asset_id.to_string(),
        target: need_ids,
        available,
    };
    // Finding 028: the table below has `need + 1` entries, so a count above
    // the holdings is refused first: the table is bounded by what the
    // wallet holds, never by the request (10^9 ids typed used to ask for
    // about 16 GB and abort).
    if need_ids > available {
        return Err(insufficient());
    }
    let need = need_ids as usize;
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
        return Err(insufficient());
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
            return Err(insufficient());
        };
        i = next;
    }
    picked.sort_by_key(|c| c.unique_id.unwrap_or(0));
    // `sum == target` for coins that hold whole ids (every valid coin). A
    // corrupt row's fraction is not asserted here (no panic on data from
    // disk, AGENTS rule 5): `draft_asset_send` compares the selection with
    // the request and refuses a mismatch with a typed error (P6-V36).
    let sum: i64 = picked.iter().map(|c| c.amount).sum();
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
