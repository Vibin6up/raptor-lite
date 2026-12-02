//! Ledger: the wallet's transaction and coin state machine (P3-B1-1 +
//! P3-B1-2, PLAN §6.3/§6.4).
//!
//! The [`Ledger`] is the single owner of wallet transaction state. It
//! persists to `wallet.sqlite` (the `rl-store` database) and is fed by a
//! ledger-owned [`LedgerEvent`] enum — rl-wallet never sees rl-spv types:
//!
//! - [`LedgerEvent::SeenUnconfirmed`] — a peer relayed an unconfirmed tx. A
//!   tx is `Unverified` until a second peer or our own broadcast confirms it
//!   (PLAN §6.3); from then on it is `Pending`.
//! - [`LedgerEvent::OwnBroadcast`] — we broadcast the tx ourselves; it counts
//!   as the second confirmation source immediately. We authored and signed
//!   it, so the inputs it consumes are marked `spent_by` at broadcast
//!   (Fable F7), not at mining.
//! - [`LedgerEvent::Mined`] — the tx was seen in a block; it becomes
//!   `Confirmed(height)` (an `Instant` tx joins it there, §6.3). An unmined
//!   tx that held one of its inputs lost that double spend: it becomes
//!   `Conflicted` in the same apply (P6-X79).
//! - [`LedgerEvent::Tip`] — new chain tip with the PoW-verified frontier and
//!   ChainLock height. Drives the Final rule (below) and chain context, which
//!   is persisted so close/reopen keeps everything.
//! - [`LedgerEvent::InstantLocked`] — a verified IS lock: Pending → Instant
//!   (only while InstantSend is live — rl-spv owns live-mode detection and
//!   emits this only then, §5.9).
//! - [`LedgerEvent::Reorg`] — everything mined above the fork point rolls
//!   back to Pending; a rolled-back tx is valid and signed (proven mined
//!   once), so it keeps holding its inputs while Pending; coinbase/future
//!   maturity recomputes from the new tip (§5.10).
//! - [`LedgerEvent::Conflict`] — an unconfirmed tx lost a conflict to `by`
//!   → Conflicted (the loser releases the inputs it held and stays
//!   Conflicted, unless a reorg puts it in a block: then `Mined` confirms
//!   it, P6-X79 review C1).
//! - [`LedgerEvent::Dropped`] — an unconfirmed tx went 48 h unseen (the 48 h
//!   clock is owned by the Broadcaster, P3-B3-2) → Dropped (and releases
//!   the inputs it held).
//! - [`LedgerEvent::OwnBroadcastUndone`] — an own send that was recorded
//!   before its broadcast (P6-X01) was provably not taken by the network:
//!   the provisional row, its outputs and its input holds are removed, as
//!   if the send had never been recorded.
//!
//! **Final rule (PLAN §5.13):** a confirmed tx at height `h` is `Final` when
//! it has at least [`FINALITY_DEPTH`] (6) confirmations and every header
//! through the 6th confirmation is PoW-verified (`pow_verified_through ≥ h+5`),
//! or a ChainLock sits at or above `h`.
//!
//! **Balances (PLAN §6.4):**
//!
//! - Available = Confirmed + Final incoming + Instant incoming, plus our own
//!   unconfirmed change (internal-chain outputs of txs that spend one of our
//!   coins);
//! - Pending = Unverified + Pending incoming (not our own change);
//! - Locked = Maturing + FutureLocked coins whose triggers have not fired
//!   yet;
//! - Maturing = immature coinbase (mining and smartnode rewards, operator
//!   fees: fewer than 101 confirmations), a subtotal of Locked as Instant is
//!   of Available. Home shows it on its own line (P6-X36), and Locked
//!   (futures) shows Locked − Maturing.
//!
//! Assets are 0 RTM by consensus and are listed per asset id (see
//! [`UtxoView::asset_id`]), never in these RTM balances.

mod error;
pub mod issue_query;
#[cfg(test)]
mod query_tests;

pub use error::LedgerError;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::coinselect::DUST_LIMIT_SATS;
use rl_primitives::address::Address;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, FutureTx, OutPoint, RawTx, TxOut, Txid};
use rl_store::WalletDb;
use rusqlite::{Connection, OptionalExtension, params};

/// Confirmations required for the Final rule (PLAN §5.13, FINALITY_DEPTH).
pub const FINALITY_DEPTH: u64 = 6;

/// Coinbase/smartnode reward maturity by consensus (PLAN §5.13): Core's
/// `COINBASE_MATURITY`, checked as `nSpendHeight - coin.nHeight <
/// COINBASE_MATURITY` with `nSpendHeight = tip + 1` (Raptoreum Core
/// `src/consensus/tx_verify.cpp:354`), so a block may spend a coinbase at
/// 100 confirmations. The wallet waits one block more:
/// [`COINBASE_SPENDABLE_CONFIRMATIONS`].
pub const COINBASE_MATURITY: u64 = 100;

/// Confirmations this wallet waits before it counts or spends a coinbase
/// coin (mining reward, smartnode reward, operator fee): 101, Core's wallet
/// rule (`src/wallet/wallet.cpp:6411` `GetBlocksToMaturity = max(0,
/// (COINBASE_MATURITY + 1) - chain_depth)`). At exactly 100 a peer one
/// block behind, or a one-block reorg, refuses the spend as premature
/// (P6-X36, the owner, 11-26). Every maturity decision in this crate — the
/// [`FLAG_IMMATURE`] bit that Send, Send all, the sweep and Input
/// consolidation read, and the Locked/Maturing balances — goes through
/// [`coinbase_spendable`].
pub const COINBASE_SPENDABLE_CONFIRMATIONS: u64 = COINBASE_MATURITY + 1;

/// May a coinbase coin mined at `height` be counted and spent at `tip`?
/// Its confirmations (`tip - height + 1`; a height above the tip has one)
/// must reach [`COINBASE_SPENDABLE_CONFIRMATIONS`].
#[must_use]
pub fn coinbase_spendable(height: u64, tip: u64) -> bool {
    tip.saturating_sub(height) + 1 >= COINBASE_SPENDABLE_CONFIRMATIONS
}

/// Tx type of a coinbase transaction (`TxType::Coinbase` on the wire).
const TX_TYPE_COINBASE: u16 = 5;

/// Tx type of a future transaction (`TxType::Future`, PLAN §3.5).
const TX_TYPE_FUTURE: u16 = 7;

/// Coin-flag bits in `utxos.flags` (PLAN §6.3, independent of tx state).
/// `Immature` is maintained by the ledger (see `refresh_coinbase_flags`);
/// `FutureLocked` is intrinsic (a type-7 payload's lock output); `Asset`
/// marks an asset-transfer output; `Frozen` is user coin control.
pub const FLAG_IMMATURE: u32 = 1;
pub const FLAG_FUTURE_LOCKED: u32 = 2;
pub const FLAG_ASSET: u32 = 4;
pub const FLAG_FROZEN: u32 = 8;

/// P2PKH: `OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG`.
const P2PKH_LEN: usize = 25;
/// P2SH: `OP_HASH160 <20> OP_EQUAL`.
const P2SH_LEN: usize = 23;

/// Transaction states (PLAN §6.3). All seven are reached in this module:
/// `Instant` on a verified IS lock, `Conflicted`/`Dropped` on conflict and
/// the 48 h drop, with reorg rolling mined txs back to `Pending`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxStatus {
    /// Seen from exactly one peer; not trusted yet.
    Unverified,
    /// Seen from two peers, or our own broadcast.
    Pending,
    /// InstantSend-locked (P3-B1-2).
    Instant,
    /// Mined at some height; [`Ledger::confirms`] tells how deep.
    Confirmed,
    /// Final per the Final rule: depth 6 with PoW coverage, or ChainLock.
    Final,
    /// Conflict / reorg loser (P3-B1-2).
    Conflicted,
    /// Dropped from the mempool without mining (P3-B1-2).
    Dropped,
}

impl TxStatus {
    /// The value stored in the `status` TEXT columns.
    const fn db(self) -> &'static str {
        match self {
            TxStatus::Unverified => "Unverified",
            TxStatus::Pending => "Pending",
            TxStatus::Instant => "Instant",
            TxStatus::Confirmed => "Confirmed",
            TxStatus::Final => "Final",
            TxStatus::Conflicted => "Conflicted",
            TxStatus::Dropped => "Dropped",
        }
    }

    /// Parse a stored status string (`transactions.status` /
    /// `utxos.status`). [`Ledger::status_of`] uses it too; the query paths
    /// that fetch a row's status in the same statement as the row (Fable
    /// 033) parse it in place instead of re-querying per row.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Unverified" => TxStatus::Unverified,
            "Pending" => TxStatus::Pending,
            "Instant" => TxStatus::Instant,
            "Confirmed" => TxStatus::Confirmed,
            "Final" => TxStatus::Final,
            "Conflicted" => TxStatus::Conflicted,
            "Dropped" => TxStatus::Dropped,
            _ => return None,
        })
    }
}

/// Ledger-owned input events (PLAN §6.3). rl-wallet defines them itself;
/// rl-spv translates its own event stream into these.
#[derive(Clone, Debug)]
pub enum LedgerEvent {
    /// A peer relayed `tx` unconfirmed. `peers` is how many distinct peers
    /// have now relayed it (2+ promotes Unverified → Pending).
    SeenUnconfirmed { tx: RawTx, peers: u32 },
    /// We broadcast `tx` ourselves. Counts as a second confirmation source.
    OwnBroadcast { tx: RawTx },
    /// `tx` was mined in the block `block_hash` at `height`. P6-X79: an
    /// unmined tx that held one of `tx`'s inputs lost that double spend and
    /// becomes `Conflicted` (by `tx`) in the same apply
    /// ([`Ledger::unmined_holders`] lists them beforehand).
    Mined {
        tx: RawTx,
        height: u64,
        block_hash: Hash256,
    },
    /// New tip. `pow_verified_through` is the highest contiguous header
    /// whose PoW we have verified; `chainlocked_height` is the ChainLock
    /// height if one is in force (≥ it ⇒ Final).
    Tip {
        height: u64,
        pow_verified_through: u64,
        chainlocked_height: Option<u64>,
    },
    /// A verified InstantSend lock arrived for `txid`: Pending → Instant
    /// (PLAN §6.3). Only while InstantSend is live: rl-spv owns live-mode
    /// detection (§5.9/§3.9) and emits this only when a verified lock
    /// actually arrives, so a lock here is always a live-lock fact.
    /// A lock on an already-mined row (`Confirmed`/`Final`) sets the
    /// `instant_locked` flag only — no transition (P6-BADGE-1);
    /// `InvalidTransition` for any other non-`Pending` status; `UnknownTx`
    /// if the ledger never saw it.
    InstantLocked { txid: Txid },
    /// A reorg (PLAN §5.10): everything mined above `fork_height` (the fork
    /// point) rolls back to `Pending`, including `Final` (a reorg never goes
    /// past a ChainLock). A rolled-back tx was proven mined once — it is
    /// valid and signed — so it keeps holding its inputs while `Pending`
    /// (no un-spend); a conflicting tx settles them via [`LedgerEvent::Conflict`]
    /// or the tx re-mines (`on_mined` is idempotent). Coinbase and future
    /// maturity recompute from the new tip, and the chain context drops to
    /// the fork point until the next [`LedgerEvent::Tip`].
    Reorg { fork_height: u64 },
    /// An unconfirmed tx (`txid`) lost a conflict: `by` (typically a mined
    /// tx) spends one of its inputs. The loser moves
    /// Unverified/Pending/Instant → `Conflicted` and stays there — only a
    /// reorg can resurrect it: a block that then holds it confirms it
    /// (`Mined`, P6-X79 review C1; PLAN §6.3 "conflict seen").
    Conflict { txid: Txid, by: Txid },
    /// An unconfirmed tx went 48 h unseen (PLAN §5.9): Unverified/Pending/
    /// Instant → `Dropped`, terminal. The 48 h clock itself is owned by the
    /// Broadcaster (P3-B3-2), which emits this event when it fires.
    Dropped { txid: Txid },
    /// P6-X01 (closing-review finding 103): an own send is recorded with
    /// [`LedgerEvent::OwnBroadcast`] BEFORE it is handed to the network, so
    /// a kill during the broadcast cannot forget it. When the broadcast then
    /// proves the tx was not taken (never written to a peer, or rejected by
    /// every peer it was written to), this event undoes that provisional
    /// record: the row and its outputs are deleted and its inputs become
    /// spendable again.
    ///
    /// It only undoes a row that is still exactly what `OwnBroadcast` wrote:
    /// own, `Pending`, unmined, relayed by no peer, and with none of its
    /// outputs spent. Any other row (a peer relayed it, a lock or a block
    /// arrived, the txid is unknown) is left as it is — the network knows
    /// the tx, so the wallet keeps it. Never an error for those cases.
    OwnBroadcastUndone { txid: Txid },
}

/// Chain context the Final rule needs; persisted in `settings` so
/// close/reopen restores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainContext {
    pub tip_height: Option<u64>,
    pub pow_verified_through: u64,
    pub chainlocked_height: Option<u64>,
}

impl ChainContext {
    fn empty() -> Self {
        Self {
            tip_height: None,
            pow_verified_through: 0,
            chainlocked_height: None,
        }
    }
}

/// Balances (PLAN §6.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balances {
    /// Confirmed + Final incoming + Instant incoming, plus our own
    /// unconfirmed change (own-change `Pending`; an `Unverified` coin — one
    /// peer's word — counts nowhere, Fable F17). `instant` is included in
    /// this total.
    pub available: u64,
    /// Pending incoming that is not our own change. An `Unverified` coin
    /// (seen from exactly one peer) counts nowhere: it is one peer's word
    /// and a forged spend must not inflate any balance (Fable F17).
    pub pending: u64,
    /// Instant incoming, a subtotal of `available` (PLAN §6.4 lists it
    /// inside Available so the UI can show it separately).
    pub instant: u64,
    /// Locked: immature coinbase (fewer than
    /// [`COINBASE_SPENDABLE_CONFIRMATIONS`] confirmations, the `maturing`
    /// subtotal) plus FutureLocked coins whose triggers have not fired yet.
    /// The next unlock time per coin comes from [`Ledger::utxos`]
    /// (height/time + the type-7 payload).
    pub locked: u64,
    /// Maturing (P6-X36): the immature coinbase part of `locked` — mining
    /// and smartnode rewards and operator fees with fewer than
    /// [`COINBASE_SPENDABLE_CONFIRMATIONS`] confirmations. A subtotal of
    /// `locked`, as `instant` is of `available`: `locked - maturing` is the
    /// future-locked part.
    pub maturing: u64,
}

/// One row of the `utxos` table — a coin the ledger tracks (ours or not).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UtxoView {
    pub txid: Txid,
    pub vout: u32,
    pub address: String,
    pub amount_sat: u64,
    pub status: TxStatus,
    /// Height of the creating tx, once mined.
    pub height: Option<u64>,
    /// The coin came from a coinbase output (spendable at
    /// [`COINBASE_SPENDABLE_CONFIRMATIONS`] confirmations).
    pub is_coinbase: bool,
    /// Set once a spending tx holds the coin (our own broadcast marks it at
    /// broadcast, Fable F7; peer-seen spends at mining) — who spent it.
    pub spent_by: Option<(Txid, u32)>,
    /// Coin-flag bitmask (PLAN §6.3): [`FLAG_IMMATURE`] |
    /// [`FLAG_FUTURE_LOCKED`] | [`FLAG_ASSET`] | [`FLAG_FROZEN`].
    pub flags: u32,
    /// Present when the coin is an asset-transfer output: the asset id
    /// (txid hex, display order, of the creating NewAsset tx).
    pub asset_id: Option<String>,
    /// Present when the coin is an asset-transfer output: the held amount
    /// in base units (`CAssetTransfer.nAmount`; the output itself carries
    /// 0 RTM, spec 06).
    pub asset_amount: Option<i64>,
    /// Present when the coin is a unique asset output: the first unique id
    /// held (the range is `[id, id + nAmount / COIN)`, spec 06).
    pub asset_unique_id: Option<u64>,
}

impl UtxoView {
    /// Coinbase/smartnode coin with fewer than
    /// [`COINBASE_SPENDABLE_CONFIRMATIONS`] confirmations at `tip` (PLAN
    /// §5.13, [`coinbase_spendable`]). Mirrors the maintained
    /// [`FLAG_IMMATURE`] bit, computed live so close/reopen never shows a
    /// stale value.
    pub fn is_immature(&self, tip: Option<u64>) -> bool {
        !is_mature(self, tip)
    }

    /// The coin is a type-7 payload's lock output (PLAN §3.5). Whether it is
    /// spendable *now* depends on the triggers — the same rule the Locked
    /// balance and [`Ledger::selectable_utxos`] evaluate ([`future_mature`],
    /// spec 05 §3.5): the flag stays set in storage; the selectable list
    /// hands down a view with it cleared once the triggers have fired.
    pub fn is_future_locked(&self) -> bool {
        self.flags & FLAG_FUTURE_LOCKED != 0
    }

    /// The coin is an asset-transfer output (0 RTM; never an RTM input,
    /// PLAN §3.6).
    pub fn is_asset(&self) -> bool {
        self.flags & FLAG_ASSET != 0
    }

    /// User-frozen coin (coin control, PLAN §6.3): never selected for
    /// spends until unfrozen.
    pub fn is_frozen(&self) -> bool {
        self.flags & FLAG_FROZEN != 0
    }
}

#[cfg(test)]
thread_local! {
    /// P6-V41c test probe: the coin rows and tx bodies the last
    /// [`Ledger::balances`] call on this thread read.
    static BALANCE_READS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// The wallet ledger: tx + coin state machine over `wallet.sqlite`.
///
/// Not `Sync`; a single thread (the wallet) drives it. All events go through
/// [`Ledger::apply`], each inside one SQLite transaction.
#[derive(Debug)]
pub struct Ledger {
    db: WalletDb,
    params: Params,
    chain: ChainContext,
    /// P6-X150: the caller's batch transaction is open on our connection
    /// ([`Self::hold_header_times`]).
    times_held: bool,
    /// The stored header times, once read inside that transaction. `None`
    /// means: read the stored row.
    times: Option<BTreeMap<u64, i64>>,
    /// The heights noted inside that transaction: every save of it keeps
    /// them, booked yet or not.
    times_kept: std::collections::BTreeSet<u64>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Map a P2PKH/P2SH output script to its address string, if decodable.
/// Asset-transfer outputs (spec 06 §3.6) are represented by the payee of
/// their 25-byte P2PKH prefix.
fn output_address(script: &[u8], params: &Params) -> Option<String> {
    let s = Script::new(script.to_vec());
    if s.is_asset_script() {
        // The trailing payload makes no payee by itself; the prefix must
        // be a full P2PKH frame. is_p2pkh() requires len == 25 and so can
        // not see past the payload — re-check the frame bytes here.
        if !(script.len() >= P2PKH_LEN
            && script[0] == 0x76
            && script[1] == 0xA9
            && script[2] == 0x14
            && script[23] == 0x88
            && script[24] == 0xAC)
        {
            return None;
        }
        let h: [u8; 20] = script[3..23].try_into().ok()?;
        return Some(Address::p2pkh(Hash160::from_stored(h)).display(params));
    }
    if s.is_p2pkh() && script.len() == P2PKH_LEN {
        let h: [u8; 20] = script[3..23].try_into().ok()?;
        Some(Address::p2pkh(Hash160::from_stored(h)).display(params))
    } else if s.is_p2sh() && script.len() == P2SH_LEN {
        let h: [u8; 20] = script[2..22].try_into().ok()?;
        Some(Address::p2sh(Hash160::from_stored(h)).display(params))
    } else {
        None
    }
}

/// Coin flags for output `vout` of `tx` (PLAN §6.3 coin flags):
/// [`FLAG_ASSET`] on asset-transfer outputs (with the full
/// [`AssetTransfer`] recorded — id, amount, unique id) and
/// [`FLAG_FUTURE_LOCKED`] on a type-7 payload's designated lock output
/// (spec 05 §3.5). A malformed type-7 payload marks nothing — it cannot
/// lock anything, so no output is FutureLocked. An output that looks like
/// an asset script but whose transfer does not parse gets the flag without
/// the data (the row stays out of asset balances until it can be read).
fn output_flags(tx: &RawTx, vout: usize, out: &TxOut) -> (u32, Option<AssetTransfer>) {
    let s = Script::new(out.script.clone());
    let mut flags = 0u32;
    let mut transfer: Option<AssetTransfer> = None;
    if s.is_asset_script() {
        flags |= FLAG_ASSET;
        transfer = s.asset_transfer().ok();
    }
    if tx.tx_type == TX_TYPE_FUTURE
        && let Ok(f) = FutureTx::decode(&mut Decoder::new(&tx.extra_payload))
        && f.lock_output_index as usize == vout
    {
        flags |= FLAG_FUTURE_LOCKED;
    }
    (flags, transfer)
}

fn decode_tx(raw: &[u8]) -> Result<RawTx, LedgerError> {
    RawTx::decode(&mut Decoder::new(raw)).map_err(|e| LedgerError::Decode(e.to_string()))
}

/// The decode half of [`Self::future_spendable_raw`] with the raw bytes
/// (the batched [`Ledger::balances`] path passes its loaded map straight
/// through, no query).
fn future_payload_raw(raw: Option<&[u8]>) -> Result<Option<FutureTx>, LedgerError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let tx = decode_tx(raw)?;
    (tx.tx_type == TX_TYPE_FUTURE)
        .then(|| FutureTx::decode(&mut Decoder::new(&tx.extra_payload)))
        .transpose()
        .map_err(|e| LedgerError::Decode(e.to_string()))
}

fn encode_tx(tx: &RawTx) -> Result<Vec<u8>, LedgerError> {
    let mut e = Encoder::new();
    tx.encode(&mut e)
        .map_err(|e| LedgerError::Decode(e.to_string()))?;
    Ok(e.finish())
}

/// P6-V41c (finding 069 item 5): every ledger statement runs through the
/// connection's statement cache, so one a sync loop repeats — per event,
/// per output, per input — is parsed by SQLite once, not on each call.
/// Same shape as `Connection::execute` / `Connection::query_row`.
trait CachedSql {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;
    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>;
}

impl CachedSql for Connection {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        self.prepare_cached(sql)?.query_row(params, f)
    }
}

/// Unspent `utxos` columns as read by [`Ledger::balances`] (before the
/// `UtxoView` decode): txid, vout, address, amount, status, height,
/// is_coinbase, flags.
type BalanceRow = (Vec<u8>, i64, String, i64, String, Option<i64>, i64, u32);

/// [`Ledger::balances`]' coin read: the unspent rows only, served by the
/// partial index `idx_utxos_unspent` (P6-V41c; a spent coin counts nowhere).
const BALANCE_UNSPENT_SQL: &str = "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, flags FROM utxos WHERE spent_by_txid IS NULL";
/// Stored time + raw body for a [`blob_list_json`] list of txids (primary
/// key search per listed id).
const BALANCE_META_SQL: &str = "SELECT txid, time, raw FROM transactions WHERE txid IN (SELECT unhex(value) FROM json_each(?1))";
/// Every tracked outpoint (spent ones included) of a [`blob_list_json`]
/// list of txids.
const BALANCE_HELD_SQL: &str =
    "SELECT txid, vout FROM utxos WHERE txid IN (SELECT unhex(value) FROM json_each(?1))";

fn balance_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BalanceRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

/// Does a §6.4 rule decode this coin's tx body? A mined future-locked coin
/// (the type-7 payload) or an own-change candidate.
fn needs_body(r: &BalanceRow, change_addrs: &HashSet<String>) -> bool {
    (r.5.is_some() && r.7 & FLAG_FUTURE_LOCKED != 0) || own_change_candidate(r, change_addrs)
}

/// May the own-change check run on this coin? `Pending`/`Instant` on an
/// internal-chain address (the check's first test; every other coin skips
/// it before touching the body).
fn own_change_candidate(r: &BalanceRow, change_addrs: &HashSet<String>) -> bool {
    matches!(
        TxStatus::parse(&r.4),
        Some(TxStatus::Pending | TxStatus::Instant)
    ) && change_addrs.contains(&r.2)
}

/// The internal-chain (change) addresses (PLAN §6.5: chain 1 = internal).
fn load_change_addrs(conn: &Connection) -> Result<HashSet<String>, LedgerError> {
    let mut stmt = conn.prepare_cached("SELECT address FROM addresses WHERE chain = 1")?;
    let addrs = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<HashSet<String>, _>>()?;
    Ok(addrs)
}

/// Stored time + raw body per txid (the own-change and future rules' input).
type TxMeta = HashMap<Vec<u8>, (i64, Option<Vec<u8>>)>;

/// Stored time + raw body of the listed txids, keyed by txid bytes.
fn load_tx_meta(conn: &Connection, txids: &BTreeSet<&[u8]>) -> Result<TxMeta, LedgerError> {
    if txids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare_cached(BALANCE_META_SQL)?;
    let rows = stmt
        .query_map(params![blob_list_json(txids.iter().copied())], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })?
        .collect::<Result<HashMap<_, _>, _>>()?;
    Ok(rows)
}

/// Every tracked outpoint (spent ones included) of the listed txids.
fn load_held(
    conn: &Connection,
    txids: &BTreeSet<Vec<u8>>,
) -> Result<HashSet<(Vec<u8>, i64)>, LedgerError> {
    if txids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut stmt = conn.prepare_cached(BALANCE_HELD_SQL)?;
    let held = stmt
        .query_map(
            params![blob_list_json(txids.iter().map(Vec::as_slice))],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(held)
}

/// A JSON array of lowercase hex strings, one per blob: the `?1` of a
/// `… IN (SELECT unhex(value) FROM json_each(?1))` id list (P6-V41c). One
/// cached statement serves any list length — no per-length SQL text and no
/// bound-parameter limit.
pub fn blob_list_json<'a>(blobs: impl IntoIterator<Item = &'a [u8]>) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::from("[");
    for (i, blob) in blobs.into_iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push('"');
        for &b in blob {
            s.push(char::from(HEX[usize::from(b >> 4)]));
            s.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
        s.push('"');
    }
    s.push(']');
    s
}

/// Raw `utxos` columns as read by [`Ledger::utxos`] (before the `UtxoView`
/// decode).
type UtxoListRow = (
    Vec<u8>,
    i64,
    String,
    i64,
    String,
    Option<i64>,
    i64,
    Option<Vec<u8>>,
    Option<i64>,
    u32,
    Option<String>,
    Option<i64>,
    Option<i64>,
);

/// A stored `transactions` row, as read before an update.
struct TxRow {
    status: TxStatus,
    relay_peer_count: i64,
}

/// Values written when a `transactions` row is first inserted.
struct TxInsert {
    raw: Vec<u8>,
    status: TxStatus,
    height: Option<i64>,
    block_hash: Option<Vec<u8>>,
    time: i64,
    first_seen: i64,
    amount_in: u64,
    amount_out: u64,
    fee: u64,
    relay: i64,
}

/// Values written when an existing `transactions` row advances.
struct TxUpdate {
    status: TxStatus,
    height: Option<i64>,
    block_hash: Option<Vec<u8>>,
    /// New `time` value; `None` keeps the stored one (unconfirmed paths).
    time: Option<i64>,
    amount_in: u64,
    amount_out: u64,
    fee: u64,
    relay: i64,
}

impl Ledger {
    /// Create a new empty ledger (fresh file) at `path`.
    pub fn create(path: impl AsRef<std::path::Path>, params: Params) -> Result<Self, LedgerError> {
        let db = WalletDb::create(path)?;
        Ok(Self {
            db,
            params,
            chain: ChainContext::empty(),
            times_held: false,
            times: None,
            times_kept: Default::default(),
        })
    }

    /// Open an existing ledger, migrating forward if needed and restoring
    /// the persisted chain context. Pre-v3 asset rows are back-filled from
    /// their stored raw tx (migration v3 added the columns as `NULL`).
    pub fn open(path: impl AsRef<std::path::Path>, params: Params) -> Result<Self, LedgerError> {
        let db = WalletDb::open(path)?;
        let chain = load_chain(&db)?;
        let ledger = Self {
            db,
            params,
            chain,
            times_held: false,
            times: None,
            times_kept: Default::default(),
        };
        backfill_asset_rows(ledger.db.conn())?;
        Ok(ledger)
    }

    /// P6-V04-F1 (finding 012 item 4): open an existing ledger read-only
    /// ([`WalletDb::open_read_only`]: SQLite read-only, 5 s busy timeout)
    /// for readers beside a running writer. Nothing is migrated or
    /// back-filled; every write through this handle fails.
    pub fn open_read_only(
        path: impl AsRef<std::path::Path>,
        params: Params,
    ) -> Result<Self, LedgerError> {
        let db = WalletDb::open_read_only(path)?;
        let chain = load_chain(&db)?;
        Ok(Self {
            db,
            params,
            chain,
            times_held: false,
            times: None,
            times_kept: Default::default(),
        })
    }

    /// The underlying store (for other wallet modules that own their tables).
    pub fn db(&self) -> &WalletDb {
        &self.db
    }

    /// The network parameters used for address decoding.
    pub fn params(&self) -> Params {
        self.params
    }

    /// Persisted chain context (tip, PoW frontier, ChainLock).
    pub fn chain(&self) -> ChainContext {
        self.chain
    }

    /// Apply one ledger event. The whole event runs inside one SQLite
    /// savepoint, so a failure mid-event rolls back and leaves the ledger
    /// unchanged.
    ///
    /// P6-V41a (finding 057 item 3): a savepoint, not `BEGIN`/`COMMIT`. On
    /// its own it is the same transaction (`SAVEPOINT` outside a transaction
    /// begins one, `RELEASE` commits it). Inside a caller's transaction (the
    /// sync driver's one transaction per scan batch, which also writes the
    /// resume marker) it nests: the event commits with the batch, and a
    /// failed event rolls back only its own changes. The statements are
    /// cached on the connection.
    pub fn apply(&mut self, ev: &LedgerEvent) -> Result<(), LedgerError> {
        self.apply_id(ev, None)
    }

    /// P6-X162: apply an event whose tx's id was computed once on the
    /// bytes as they arrived (the scan/live hot path). `id` is that
    /// carried id; `None` keeps the old behaviour (recompute). In debug
    /// builds every booking proves the carried id matches the body, so a
    /// stale id can never be written.
    pub fn apply_id(&mut self, ev: &LedgerEvent, id: Option<Txid>) -> Result<(), LedgerError> {
        if matches!(ev, LedgerEvent::Reorg { .. }) {
            // It rewrites the stored times (P6-X150).
            self.times = None;
            self.times_kept.clear();
        }
        let conn = self.db.conn();
        conn.prepare_cached("SAVEPOINT ledger_apply")?.execute([])?;
        // Every arm must return its Result into `outcome` — never `?` out of
        // the arm itself: a mid-handler error must fall through to the
        // ROLLBACK TO below (an early `?` would leave the savepoint open on
        // the shared connection and poison every later event).
        let outcome: Result<Option<ChainContext>, LedgerError> = match ev {
            LedgerEvent::SeenUnconfirmed { tx, peers } => {
                self.on_seen(tx, *peers, conn, id).map(|_| None)
            }
            LedgerEvent::OwnBroadcast { tx } => {
                let _ = id;
                self.on_own_broadcast(tx, conn).map(|_| None)
            }
            LedgerEvent::Mined {
                tx,
                height,
                block_hash,
            } => self
                .on_mined(tx, *height, *block_hash, conn, id)
                .map(|_| None),
            LedgerEvent::Tip {
                height,
                pow_verified_through,
                chainlocked_height,
            } => self
                .on_tip(*height, *pow_verified_through, *chainlocked_height, conn)
                .map(Some),
            LedgerEvent::InstantLocked { txid } => self.on_instant_lock(txid, conn).map(|_| None),
            LedgerEvent::Reorg { fork_height } => self.on_reorg(*fork_height, conn).map(Some),
            LedgerEvent::Conflict { txid, by } => self.on_conflict(txid, by, conn).map(|_| None),
            LedgerEvent::Dropped { txid } => self.on_drop(txid, conn).map(|_| None),
            LedgerEvent::OwnBroadcastUndone { txid } => {
                self.on_own_undone(txid, conn).map(|_| None)
            }
        };
        // Bump the change counter inside the savepoint before the RELEASE
        // (P6-A2f): readers key their history utxo-map cache on it, so the
        // bump must commit atomically with the mutation. A failed bump or
        // release falls through to the same ROLLBACK TO as a mid-handler
        // error (no open savepoint left on the shared connection).
        let outcome = match outcome {
            Ok(new_chain) => bump_change_counter(conn)
                .and_then(|_| {
                    conn.prepare_cached("RELEASE ledger_apply")
                        .and_then(|mut s| s.execute([]))
                        .map_err(LedgerError::Sql)
                })
                .map(|_| new_chain),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(new_chain) => {
                if let Some(chain) = new_chain {
                    self.chain = chain;
                }
                Ok(())
            }
            Err(e) => {
                // Best-effort rollback of this event only (a caller's
                // enclosing transaction stays open), then drop the
                // savepoint; the typed error wins.
                let _ = conn.execute_batch("ROLLBACK TO ledger_apply; RELEASE ledger_apply");
                Err(e)
            }
        }
    }

    /// Is this tx worth tracking? True when it pays one of our addresses or
    /// spends one of our outpoints (PLAN §6.3 "relevant").
    pub fn relevant(&self, tx: &RawTx) -> Result<bool, LedgerError> {
        relevant_on(self.db.conn(), &self.params, tx)
    }

    /// P6-X64b (X64-DIAG Fix 1): would a `Mined` apply of `tx` book anything?
    ///
    /// The negation of `on_mined`'s early return, via the one shared check
    /// (`would_book_on`): true when the ledger already holds a row for the
    /// txid (an unmined own send, or an earlier apply in the same scan
    /// batch) or the tx is `relevant` to the wallet. The scan path
    /// (rl-core's `on_event` ScanTx arm) asks this BEFORE touching the
    /// ledger so a bloom false positive — a tx that cannot touch the
    /// wallet — costs no ledger write, no header-times rewrite and no
    /// change-counter bump: a counter bump rebuilds the cached watch set
    /// (rl-core keys it on the counter), and a full-scan round delivers
    /// hundreds of them per batch.
    ///
    /// Cost when it returns false: one `transactions` lookup plus
    /// `relevant_on`'s cached `EXISTS` probes (at most one per output,
    /// one per input only when no output hit).
    ///
    /// The check reads the same connection state as the apply that would
    /// follow, so it and the apply agree inside an open scan batch
    /// transaction: a spend of a coin booked earlier in the batch is still
    /// seen and still books with the block's time.
    pub fn would_book(&self, tx: &RawTx) -> Result<bool, LedgerError> {
        self.would_book_id(tx, tx.txid())
    }

    /// P6-X162: the same check with the id computed once on the bytes as
    /// they arrived (the scan/live hot path) — no re-hash of the
    /// transaction.
    pub fn would_book_id(&self, tx: &RawTx, txid: Txid) -> Result<bool, LedgerError> {
        let conn = self.db.conn();
        let existing = load_tx_row(conn, &txid)?;
        would_book_on(conn, &self.params, tx, existing.as_ref())
    }

    /// Current balances (PLAN §6.4): Available (Confirmed + Final + Instant
    /// incoming + own unconfirmed change), Pending (foreign `Pending`
    /// incoming — an `Unverified` coin counts nowhere, Fable F17), Locked
    /// (Immature coinbase + still-locked FutureLocked).
    /// Assets are 0 RTM by consensus — they never contribute here.
    ///
    /// Targeted read plan (P6-V41c, finding 069 item 3; Fable 033 read every
    /// coin and every tx body): at most five cached statements, none per coin —
    /// 1. the unspent coins only (`BALANCE_UNSPENT_SQL`, partial index
    ///    `idx_utxos_unspent`): a spent coin counts in no balance;
    /// 2. the internal-chain (change) addresses;
    /// 3. the recorded header times;
    /// 4. the stored time + raw body of only the txs a rule decodes: a mined
    ///    future-locked coin's (its type-7 payload) and an unconfirmed-state
    ///    coin's on a change address (the own-change input check);
    /// 5. the tracked outpoints among only those own-change txs' input
    ///    prevouts (the "held" set the own-change check looks up).
    ///
    /// No cache: every caller reads right after a ledger write (rl-core's
    /// per-event apply and per-batch flush) or on a fresh `Ledger`
    /// (`Core::snapshot`), so a write-invalidated cache would never hit, and
    /// running totals would duplicate the tip, clock and own-change rules.
    /// The classification (`tally`) is unchanged; the old whole-table
    /// read survives test-only as `balances_full_scan`, beside the per-row
    /// oracle.
    pub fn balances(&self) -> Result<Balances, LedgerError> {
        let conn = self.db.conn();
        let rows: Vec<BalanceRow> = conn
            .prepare_cached(BALANCE_UNSPENT_SQL)?
            .query_map([], balance_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let change_addrs = load_change_addrs(conn)?;
        // The header times are read ONCE per call, and in full only for a
        // future-locked coin (the one rule that looks a height up): the
        // `effective_now` cap needs the newest entry alone (P6-X152 — a
        // large wallet records one entry per wallet block).
        let headers = if rows.iter().any(|r| r.7 & FLAG_FUTURE_LOCKED != 0) {
            load_header_times(conn)?
        } else {
            load_newest_header_time(conn)?
        };
        let now = effective_now(&headers);
        let bodies: BTreeSet<&[u8]> = rows
            .iter()
            .filter(|r| needs_body(r, &change_addrs))
            .map(|r| r.0.as_slice())
            .collect();
        let tx_meta = load_tx_meta(conn, &bodies)?;
        // The own-change check looks up each candidate's input prevouts in
        // the tracked coins (spent ones included): fetch the coins of those
        // prevout txids only. A body that does not decode is skipped here
        // and reported by the check itself, exactly as before.
        let mut prev_txids: BTreeSet<Vec<u8>> = BTreeSet::new();
        for row in rows
            .iter()
            .filter(|r| own_change_candidate(r, &change_addrs))
        {
            if let Some((_, Some(raw))) = tx_meta.get(&row.0)
                && let Ok(tx) = decode_tx(raw)
            {
                prev_txids.extend(
                    tx.inputs
                        .iter()
                        .map(|input| input.prev_out.txid.as_bytes().to_vec()),
                );
            }
        }
        let held = load_held(conn, &prev_txids)?;
        #[cfg(test)]
        BALANCE_READS.with(|c| c.set((rows.len(), tx_meta.len())));
        self.tally(rows, &change_addrs, &headers, now, &tx_meta, &held)
    }

    /// Main's pre-P6-V41c read plan, test-only: every coin (the spent ones
    /// feed `held`) and every tx body, then the same [`Self::tally`]. The
    /// write-path tests assert [`Self::balances`] equals it and the oracle.
    #[cfg(test)]
    fn balances_full_scan(&self) -> Result<Balances, LedgerError> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(
            "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, flags, spent_by_txid
             FROM utxos",
        )?;
        let all: Vec<(BalanceRow, Option<Vec<u8>>)> = stmt
            .query_map([], |r| Ok((balance_row(r)?, r.get(8)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let held: HashSet<(Vec<u8>, i64)> = all.iter().map(|(r, _)| (r.0.clone(), r.1)).collect();
        let change_addrs = load_change_addrs(conn)?;
        let headers = load_header_times(conn)?;
        let now = effective_now(&headers);
        let mut tx_meta: HashMap<Vec<u8>, (i64, Option<Vec<u8>>)> = HashMap::new();
        let mut txs = conn.prepare("SELECT txid, time, raw FROM transactions")?;
        let rows: Vec<(Vec<u8>, i64, Option<Vec<u8>>)> = txs
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        tx_meta.extend(rows.into_iter().map(|(t, tm, r)| (t, (tm, r))));
        let unspent: Vec<BalanceRow> = all
            .into_iter()
            .filter(|(_, spent_by)| spent_by.is_none())
            .map(|(r, _)| r)
            .collect();
        self.tally(unspent, &change_addrs, &headers, now, &tx_meta, &held)
    }

    /// The §6.4 classification of the unspent `rows` (Fable 033's loop,
    /// unchanged by P6-V41c): `tx_meta` must hold every body a rule decodes
    /// and `held` every tracked outpoint an own-change input can name.
    fn tally(
        &self,
        rows: Vec<BalanceRow>,
        change_addrs: &HashSet<String>,
        headers: &BTreeMap<u64, i64>,
        now: i64,
        tx_meta: &HashMap<Vec<u8>, (i64, Option<Vec<u8>>)>,
        held: &HashSet<(Vec<u8>, i64)>,
    ) -> Result<Balances, LedgerError> {
        let mut available = 0u64;
        let mut pending = 0u64;
        let mut instant = 0u64;
        let mut locked = 0u64;
        let mut maturing = 0u64;
        for (txid_bytes, vout, address, amount, status, height, coinbase, flags) in rows {
            let row = UtxoView {
                txid: hash_from_bytes(txid_bytes, "utxos.txid")?,
                vout: vout as u32,
                address,
                amount_sat: amount as u64,
                status: TxStatus::parse(&status)
                    .ok_or_else(|| LedgerError::Corrupt(format!("utxos.status {status:?}")))?,
                height: height.map(|h| h as u64),
                is_coinbase: coinbase == 1,
                spent_by: None,
                flags,
                asset_id: None,
                asset_amount: None,
                asset_unique_id: None,
            };
            let tip = self.chain.tip_height;
            // Unmined coins settle by tx state; mined coins first check the
            // two Locked conditions (maturity, future lock).
            if row.height.is_none() {
                match row.status {
                    // InstantSend-locked: usable now (§6.4). Incoming counts
                    // in Available plus its own `instant` subtotal; own
                    // change is just available (the subtotal tracks incoming
                    // only).
                    TxStatus::Instant => {
                        available = available.saturating_add(row.amount_sat);
                        if !self.is_own_change_inmem(&row, change_addrs, tx_meta, held)? {
                            instant = instant.saturating_add(row.amount_sat);
                        }
                    }
                    TxStatus::Pending => {
                        if self.is_own_change_inmem(&row, change_addrs, tx_meta, held)? {
                            available = available.saturating_add(row.amount_sat);
                        } else {
                            pending = pending.saturating_add(row.amount_sat);
                        }
                    }
                    // Unverified is one peer's word (Fable F17): it counts
                    // nowhere — not even in `pending` — so a forged spend
                    // cannot inflate any balance. Conflicted/Dropped (and a
                    // stray mined-state row with no height) count nowhere.
                    _ => {}
                }
                continue;
            }
            if !is_mature(&row, tip) {
                // Immature coinbase/smartnode reward (PLAN §5.13): Locked,
                // and its Maturing subtotal (P6-X36).
                locked = locked.saturating_add(row.amount_sat);
                maturing = maturing.saturating_add(row.amount_sat);
                continue;
            }
            if row.is_future_locked() && !self.future_unlocked_inmem(&row, headers, tx_meta, now)? {
                // A type-7 lock output whose triggers have not fired (§3.5).
                locked = locked.saturating_add(row.amount_sat);
                continue;
            }
            match row.status {
                TxStatus::Confirmed | TxStatus::Final => {
                    available = available.saturating_add(row.amount_sat);
                }
                TxStatus::Instant => {
                    // InstantSend is live and the lock is verified: count it
                    // in Available now (§6.4), tracked as its own subtotal.
                    available = available.saturating_add(row.amount_sat);
                    instant = instant.saturating_add(row.amount_sat);
                }
                TxStatus::Pending => {
                    if self.is_own_change_inmem(&row, change_addrs, tx_meta, held)? {
                        available = available.saturating_add(row.amount_sat);
                    } else {
                        pending = pending.saturating_add(row.amount_sat);
                    }
                }
                // Unverified: one peer's word — counts nowhere (Fable F17).
                // Conflicted/Dropped: not counted.
                _ => {}
            }
        }
        Ok(Balances {
            available,
            pending,
            instant,
            locked,
            maturing,
        })
    }

    /// The pre-Fable-033 `balances`: one query per own-change row
    /// ([`Self::is_own_change`]) and a full header-times reload + raw fetch
    /// per locked coin (via [`Self::future_unlocked`]). Test-only oracle —
    /// the generated-ledger test asserts [`Self::balances`] matches this
    /// byte for byte.
    #[cfg(test)]
    fn balances_oracle(&self) -> Result<Balances, LedgerError> {
        let conn = self.db.conn();
        let mut available = 0u64;
        let mut pending = 0u64;
        let mut instant = 0u64;
        let mut locked = 0u64;
        let mut maturing = 0u64;
        let mut stmt = conn.prepare(
            "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, flags
             FROM utxos WHERE spent_by_txid IS NULL",
        )?;
        type OracleRow = (Vec<u8>, i64, String, i64, String, Option<i64>, i64, u32);
        let raw: Vec<OracleRow> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (txid_bytes, vout, address, amount, status, height, coinbase, flags) in raw {
            let row = UtxoView {
                txid: hash_from_bytes(txid_bytes, "utxos.txid")?,
                vout: vout as u32,
                address,
                amount_sat: amount as u64,
                status: TxStatus::parse(&status)
                    .ok_or_else(|| LedgerError::Corrupt(format!("utxos.status {status:?}")))?,
                height: height.map(|h| h as u64),
                is_coinbase: coinbase == 1,
                spent_by: None,
                flags,
                asset_id: None,
                asset_amount: None,
                asset_unique_id: None,
            };
            let tip = self.chain.tip_height;
            if row.height.is_none() {
                match row.status {
                    TxStatus::Instant => {
                        available = available.saturating_add(row.amount_sat);
                        if !self.is_own_change(&row, conn)? {
                            instant = instant.saturating_add(row.amount_sat);
                        }
                    }
                    TxStatus::Pending => {
                        if self.is_own_change(&row, conn)? {
                            available = available.saturating_add(row.amount_sat);
                        } else {
                            pending = pending.saturating_add(row.amount_sat);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if !is_mature(&row, tip) {
                locked = locked.saturating_add(row.amount_sat);
                maturing = maturing.saturating_add(row.amount_sat);
                continue;
            }
            if row.is_future_locked() && !self.future_unlocked(&row)? {
                locked = locked.saturating_add(row.amount_sat);
                continue;
            }
            match row.status {
                TxStatus::Confirmed | TxStatus::Final => {
                    available = available.saturating_add(row.amount_sat);
                }
                TxStatus::Instant => {
                    available = available.saturating_add(row.amount_sat);
                    instant = instant.saturating_add(row.amount_sat);
                }
                TxStatus::Pending => {
                    if self.is_own_change(&row, conn)? {
                        available = available.saturating_add(row.amount_sat);
                    } else {
                        pending = pending.saturating_add(row.amount_sat);
                    }
                }
                _ => {}
            }
        }
        Ok(Balances {
            available,
            pending,
            instant,
            locked,
            maturing,
        })
    }

    /// One type-7 lock output's full state for `future list` (P4-B1-F3):
    /// the SAME maturity rule `future_unlocked` runs — `future_mature`
    /// with the confirmed time (the recorded header time when known, via
    /// `note_header_times`, else the stored tx time) and `effective_now` —
    /// plus those inputs, so the CLI countdown (`blocks_left`/`seconds_left`)
    /// and the spendable flag cannot drift apart (the old queries.rs copy
    /// used the pre-F1 `tip − h ≥ m` rule and said "locked" one block past
    /// maturity). An unconfirmed row is never spendable; unknown/unparseable
    /// payload stays locked (conservative: Locked is a safe side).
    pub fn future_lock(&self, row: &UtxoView) -> Result<FutureLockState, LedgerError> {
        let conn = self.db.conn();
        let headers = load_header_times(conn)?;
        let stored: Option<i64> = conn
            .query_row_cached(
                "SELECT time FROM transactions WHERE txid = ?1",
                params![row.txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?;
        let confirmed_time = row.height.and_then(|h| headers.get(&h).copied()).or(stored);
        let now = effective_now(&headers);
        let spendable = self.future_spendable_conn(row, confirmed_time, now)?;
        Ok(FutureLockState {
            spendable,
            confirmed_time,
            now,
        })
    }

    /// The spendable check over a fresh connection (one query for the coin's
    /// raw body) — the [`Self::future_lock`] path: `future list` runs it per
    /// listed coin, a low-frequency CLI command.
    fn future_spendable_conn(
        &self,
        row: &UtxoView,
        confirmed_time: Option<i64>,
        now: i64,
    ) -> Result<bool, LedgerError> {
        match row.height {
            Some(_) => {
                let raw: Option<Vec<u8>> = self
                    .db
                    .conn()
                    .query_row_cached(
                        "SELECT raw FROM transactions WHERE txid = ?1",
                        params![row.txid.as_bytes().to_vec()],
                        |r| r.get(0),
                    )
                    .optional()?;
                self.future_spendable_raw(row, raw.as_deref(), confirmed_time, now)
            }
            None => Ok(false),
        }
    }

    /// The one rule (Core `validateFutureCoin`, spec 05 §3.5) run against an
    /// already-fetched raw body — no query: a type-7 lock output is spendable
    /// once either trigger has fired ([`future_mature`]); an unconfirmed row
    /// is never spendable, and a missing/undecodable payload stays locked
    /// (conservative).
    fn future_spendable_raw(
        &self,
        row: &UtxoView,
        raw: Option<&[u8]>,
        confirmed_time: Option<i64>,
        now: i64,
    ) -> Result<bool, LedgerError> {
        match row.height {
            Some(height) => Ok(future_payload_raw(raw)?.is_some_and(|payload| {
                future_mature(&payload, height, self.chain.tip_height, confirmed_time, now)
            })),
            None => Ok(false),
        }
    }

    /// The batched twin of [`Self::future_unlocked`] for
    /// [`Self::balances`]: the same rule with the header times, stored time
    /// and raw body already loaded (Fable 033) — no per-coin query.
    fn future_unlocked_inmem(
        &self,
        row: &UtxoView,
        headers: &BTreeMap<u64, i64>,
        tx_meta: &HashMap<Vec<u8>, (i64, Option<Vec<u8>>)>,
        now: i64,
    ) -> Result<bool, LedgerError> {
        let meta = tx_meta.get(&row.txid.as_bytes().to_vec());
        let confirmed_time = row
            .height
            .and_then(|h| headers.get(&h).copied())
            .or_else(|| meta.map(|(t, _)| *t));
        let raw = meta.and_then(|(_, r)| r.as_deref());
        self.future_spendable_raw(row, raw, confirmed_time, now)
    }

    /// Has a type-7 lock output (`row`) become spendable yet? Delegates to
    /// [`Self::future_lock`] — the one rule the balances and the selectable
    /// list share (Core `validateFutureCoin`, spec 05 §3.5).
    fn future_unlocked(&self, row: &UtxoView) -> Result<bool, LedgerError> {
        Ok(self.future_lock(row)?.spendable)
    }

    /// The status of a tracked tx, if any.
    pub fn status_of(&self, txid: &Txid) -> Result<Option<TxStatus>, LedgerError> {
        let status: Option<String> = self
            .db
            .conn()
            .query_row_cached(
                "SELECT status FROM transactions WHERE txid = ?1",
                params![txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?;
        match status {
            Some(s) => TxStatus::parse(&s)
                .map(Some)
                .ok_or_else(|| LedgerError::Corrupt(format!("transactions.status {s:?}"))),
            None => Ok(None),
        }
    }

    /// P6-X79: the unmined txs (`Unverified`, `Pending` or `Instant`, no
    /// height) other than `tx` that hold one of `tx`'s inputs. When `tx` is
    /// mined, these are exactly the txs [`LedgerEvent::Mined`] marks
    /// `Conflicted` (the chain proved the other spend landed). rl-core reads
    /// them before the apply, to take them out of its rebroadcast registry
    /// and announce their new state afterwards.
    pub fn unmined_holders(&self, tx: &RawTx) -> Result<Vec<Txid>, LedgerError> {
        unmined_holders_on(self.db.conn(), tx, &tx.txid())
    }

    /// P6-X162: the same check with the id computed once on the bytes as
    /// they arrived (the scan/live hot path) — no re-hash of the
    /// transaction.
    pub fn unmined_holders_id(&self, tx: &RawTx, txid: &Txid) -> Result<Vec<Txid>, LedgerError> {
        unmined_holders_on(self.db.conn(), tx, txid)
    }

    /// P6-X79: a peer answered our own send with a double-spend reject
    /// (`txn-mempool-conflict`: another spend of one of its coins is
    /// already in that peer's mempool). The send is kept and its coins stay
    /// held (P6-X28: a peer's word never undoes a send), but it will probably
    /// not confirm, so its own change is no longer offered to new sends
    /// ([`Self::selectable_utxos`]) while the send stays `Pending`. Once it
    /// is mined the change is spendable as usual; once the other spend is
    /// mined it is `Conflicted`; after 48 h unseen it is `Dropped`.
    ///
    /// Marks only an own, unmined, `Pending` row; returns whether it did.
    /// The mark is the row's internal `memo` (no user text lives there;
    /// `Conflict` and `Dropped` overwrite it with their own notes), so it
    /// survives a restart. A mark bumps the change counter in the same
    /// savepoint (the selectable set changed), like [`Self::apply`]. A row
    /// already marked is left alone and returns `false` (review C2: each
    /// steady rebroadcast reports the conflict again; nothing changed).
    pub fn note_conflict_reported(&mut self, txid: &Txid) -> Result<bool, LedgerError> {
        let conn = self.db.conn();
        conn.prepare_cached("SAVEPOINT ledger_mark")?.execute([])?;
        let outcome = conn
            .execute_cached(
                "UPDATE transactions SET memo = ?2
                 WHERE txid = ?1 AND is_own = 1 AND status = 'Pending' AND height IS NULL
                   AND (memo IS NULL OR memo != ?2)",
                params![txid.as_bytes().to_vec(), CONFLICT_REPORTED_MEMO],
            )
            .map_err(LedgerError::Sql)
            .and_then(|n| {
                if n > 0 {
                    bump_change_counter(conn)?;
                }
                conn.prepare_cached("RELEASE ledger_mark")
                    .and_then(|mut s| s.execute([]))
                    .map_err(LedgerError::Sql)?;
                Ok(n > 0)
            });
        if outcome.is_err() {
            let _ = conn.execute_batch("ROLLBACK TO ledger_mark; RELEASE ledger_mark");
        }
        outcome
    }

    /// P6-X79: whether [`Self::note_conflict_reported`] marked this row.
    pub fn conflict_reported(&self, txid: &Txid) -> Result<bool, LedgerError> {
        conflict_reported_on(self.db.conn(), txid)
    }

    /// Confirmations of a mined tx: `tip - height + 1`, `None` if unmined
    /// (or unknown). A tx mined at `height` already implies a tip at least
    /// that deep, so before the first `Tip` event its count is 1.
    pub fn confirms(&self, txid: &Txid) -> Result<Option<u64>, LedgerError> {
        let height: Option<i64> = self
            .db
            .conn()
            .query_row_cached(
                "SELECT height FROM transactions WHERE txid = ?1",
                params![txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(height.map(|h| {
            let h = h as u64;
            let tip = self.chain.tip_height.map(|t| t.max(h)).unwrap_or(h);
            tip.saturating_sub(h) + 1
        }))
    }

    /// The txids whose row is `Confirmed` — the rows a [`LedgerEvent::Tip`]
    /// apply may flip to `Final` (the ledger's `on_tip`: depth ≥ 6 with the
    /// PoW frontier covering the 6th confirmation, or a ChainLock).
    /// Enumerated *before* the apply: afterwards a flipped row reads
    /// `Final` and the flip is invisible (P5-A3-F1). Served by the partial
    /// index `idx_transactions_confirmed` (migration v5): O(confirmed rows)
    /// instead of a full table walk on every tip (P6-A2f, fable-findings
    /// 022 item 1).
    pub fn confirmed_txids(&self) -> Result<Vec<Txid>, LedgerError> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT txid FROM transactions \
             WHERE status = 'Confirmed' ORDER BY txid",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let bytes = row?;
            out.push(hash_from_bytes(bytes, "transactions.txid")?);
        }
        Ok(out)
    }

    /// The txids whose row is not yet `Final`: every other status
    /// (`Unverified`, `Pending`, `Instant`, `Confirmed`, `Conflicted`,
    /// `Dropped`). The watch set keeps a spent coin's outpoint while the tx
    /// spending it is in this set (P6-M5): a send with no change pays none of
    /// our addresses, so that outpoint is the only filter element a peer can
    /// match it by. One query for the whole set: the non-`Final` rows are the
    /// recent few, while `utxos` keeps every spent coin for history.
    pub fn unfinal_txids(&self) -> Result<HashSet<Txid>, LedgerError> {
        Self::unfinal_txids_on(self.db.conn())
    }

    /// P6-V41a (finding 057 item 3): [`Self::unfinal_txids`] on a caller's
    /// already-open wallet connection — the sync driver's watch set reads
    /// it without opening a second `Ledger` (a fresh connection, the
    /// migrations check and a WAL checkpoint) per build.
    pub fn unfinal_txids_on(conn: &Connection) -> Result<HashSet<Txid>, LedgerError> {
        let mut stmt = conn.prepare_cached(UNFINAL_SQL)?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(hash_from_bytes(row?, "transactions.txid")?);
        }
        Ok(out)
    }

    /// Every tracked coin (including spent ones, for history).
    pub fn utxos(&self) -> Result<Vec<UtxoView>, LedgerError> {
        Self::utxo_rows(self.db.conn())
    }

    /// P6-V41a (finding 057 item 3): [`Self::utxos`] on a caller's
    /// already-open wallet connection (see [`Self::unfinal_txids_on`]).
    pub fn utxos_on(conn: &Connection) -> Result<Vec<UtxoView>, LedgerError> {
        Self::utxo_rows(conn)
    }

    /// P6-X152: the outpoints the watch set keeps, in `(txid, vout)` order:
    /// the unspent coins, and the spent ones whose spending tx is not `Final`
    /// yet (P6-M5). Two index-only reads on a caller's already-open wallet
    /// connection; the rows of the coins are not touched, so the read stays
    /// small for a wallet of many coins.
    pub fn watched_outpoints_on(conn: &Connection) -> Result<Vec<OutPoint>, LedgerError> {
        let mut out: Vec<OutPoint> = Vec::new();
        for sql in [WATCHED_UNSPENT_SQL, WATCHED_SPENT_SQL] {
            let mut stmt = conn.prepare_cached(sql)?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (txid, vout) = row?;
                out.push(OutPoint {
                    txid: hash_from_bytes(txid, "utxos.txid")?,
                    vout: vout as u32,
                });
            }
        }
        out.sort_unstable_by(|a, b| (a.txid.as_bytes(), a.vout).cmp(&(b.txid.as_bytes(), b.vout)));
        Ok(out)
    }

    /// P6-X152: the unspent future-locked coins, in `(txid, vout)` order (the
    /// rows [`Self::utxos`] returns for them; most wallets have none).
    pub fn future_locked_utxos(&self) -> Result<Vec<UtxoView>, LedgerError> {
        Self::utxo_rows_where(
            self.db.conn(),
            "WHERE (flags & 2) != 0 AND spent_by_txid IS NULL",
        )
    }

    /// The coins coin selection may spend (Fable F17). The ledger-side half
    /// of the [`crate::coinselect::Coin::is_spendable`] state gate:
    /// - unspent rows only — a coin a spending tx already holds is an orphan
    ///   to consensus;
    /// - `Unverified` — never: one peer's word;
    /// - `Pending` — only when it is our own change. A foreign pending coin
    ///   is a peer-delivered unsigned spend: every send built on one is
    ///   rejected by the network and burns a change index. P6-X79: not the
    ///   change of a send a peer reported as a double spend
    ///   ([`Self::note_conflict_reported`]) — a send built on it could not
    ///   confirm either;
    /// - `Instant` — kept: its lock is quorum-verified;
    /// - `Confirmed`/`Final` — as now;
    /// - `Conflicted`/`Dropped` — never: terminal.
    ///
    /// Coin flags (`frozen`, `immature`, `asset`) are still enforced by
    /// `Coin::is_spendable` inside selection. A `future-locked` output is
    /// evaluated here: it is listed once its triggers have fired — the SAME
    /// rule the balances use (`Self::future_unlocked` / [`future_mature`],
    /// spec 05 §3.5) — checked at the moment of listing, and the returned
    /// view carries the flag cleared while the stored row is untouched.
    ///
    /// The `immature` flag on the returned view is the live rule too
    /// (P6-X36-R C1): a reward that [`is_mature`] calls immature at the
    /// current tip is listed with the flag SET, whatever the stored bit
    /// says. A wallet last run under the old 100-confirmation rule opens
    /// with the bit clear at exactly 100 confirmations, and no event runs
    /// at open; the spend paths must not take that coin before the first
    /// tip event rewrites the stored bit.
    pub fn selectable_utxos(&self) -> Result<Vec<UtxoView>, LedgerError> {
        let conn = self.db.conn();
        let mut rows = Vec::new();
        for row in Self::utxo_rows(conn)? {
            if row.spent_by.is_some() {
                continue;
            }
            let keep = match row.status {
                TxStatus::Unverified => false,
                // P6-X79: not the change of a send a peer reported as a
                // double spend — it will probably never exist.
                TxStatus::Pending => {
                    self.is_own_change(&row, conn)? && !conflict_reported_on(conn, &row.txid)?
                }
                TxStatus::Instant | TxStatus::Confirmed | TxStatus::Final => true,
                TxStatus::Conflicted | TxStatus::Dropped => false,
            };
            if !keep {
                continue;
            }
            if row.is_future_locked() && !self.future_unlocked(&row)? {
                continue;
            }
            let mut view = row;
            if view.is_future_locked() {
                // Matured lock output: hand down a view with the flag
                // cleared (storage keeps it — maturity is recomputed live,
                // PLAN §3.5).
                view.flags &= !FLAG_FUTURE_LOCKED;
            }
            if !is_mature(&view, self.chain.tip_height) {
                // A reward under 101 confirmations: never spendable, even
                // where the stored bit is stale (P6-X36-R C1).
                view.flags |= FLAG_IMMATURE;
            }
            rows.push(view);
        }
        Ok(rows)
    }

    /// P6-X81 (dust): the unspent coins with the frozen bit set, in ledger
    /// order. No status filter: a frozen pending (untrusted-unconfirmed)
    /// coin is exactly what the Dust list must show so its user can
    /// unfreeze it, and a frozen Conflicted/Dropped row still says "this
    /// payment came in and was frozen". Spent coins are gone. The flags
    /// are untouched (unlike [`Self::selectable_utxos`]'s maturity
    /// recompute): the Dust list shows the coin as booked.
    pub fn frozen_coins(&self) -> Result<Vec<UtxoView>, LedgerError> {
        Ok(Self::utxo_rows(self.db.conn())?
            .into_iter()
            .filter(|row| row.spent_by.is_none() && row.flags & FLAG_FROZEN != 0)
            .collect())
    }

    /// Record verified header times (height, nTime) for the futures time
    /// trigger (spec 05 §3.5): at [`LedgerEvent::Mined`] the confirming
    /// block's recorded header time lands in `transactions.time` (the
    /// column's documented contract) instead of the ingest wall clock, and
    /// `now` is capped by the newest recorded header time
    /// (`effective_now`) — so on regtest the wallet follows the mocked
    /// chain clock (`setmocktime`) once a block with it is mined, agreeing
    /// with the node's `validateFutureCoin`. Idempotent upsert per height;
    /// entries above a reorg's fork point are pruned by [`LedgerEvent::Reorg`].
    /// Storage is bounded (P4-B1-F2): each save keeps only the heights where
    /// a wallet tx is mined plus the newest recorded entry, so a long sync
    /// or a live tip stores O(wallet txs) times, not the whole chain. The
    /// SPV layer records headers as it verifies them; until then the
    /// ledger behaves exactly as before (wall-clock time trigger).
    ///
    /// P6-X64b (X64-DIAG Fix 1): a call whose rows are ALL already stored
    /// with the same time — a recheck, or a redelivered scan tx at an
    /// already-recorded height — is a no-op: no `header_times` rewrite and
    /// no change-counter bump. The counter bump rebuilds the cached watch
    /// set (rl-core keys it on the counter), so re-logging nothing new must
    /// not cost that. A different time for a stored height (a reorg
    /// replacement) or a new height still writes and bumps, exactly as
    /// before. Skipping the write is safe because the stored row is a pure
    /// function of (map, mined heights, keep heights) and the map changed
    /// not: whatever the last save kept, this call would keep the same.
    pub fn note_header_times(&mut self, rows: &[(u64, i64)]) -> Result<(), LedgerError> {
        if rows.is_empty() {
            return Ok(());
        }
        let conn = self.db.conn();
        let held = self.times_held && !conn.is_autocommit();
        // The held map is put back only after its row is stored: an error
        // leaves `None`, and the next read takes the stored row.
        let mut map = match self.times.take() {
            Some(map) if held => map,
            _ => load_header_times(conn)?,
        };
        if !rows
            .iter()
            .any(|(height, time)| map.get(height) != Some(time))
        {
            // Nothing new to store: no rewrite, no counter bump.
            if held {
                self.times = Some(map);
            }
            return Ok(());
        }
        for (height, time) in rows {
            map.insert(*height, *time);
        }
        // The freshly recorded rows are kept through this save even if
        // they are neither a mined height nor the newest entry: the SPV
        // layer records a verified header right before the `Mined` event
        // for the tx in it, and startup records the tip (Headers phase)
        // before any scan-delivered lower height — pruning the row in
        // this save would starve the following `Mined` of its block time
        // (and a restore's old blocks would fall back to the wall clock).
        // In a batch that holds for all rows noted so far: one save per
        // batch is enough for them.
        if held {
            self.times_kept.extend(rows.iter().map(|(h, _)| *h));
        }
        let noted = rows.iter().map(|(h, _)| *h);
        save_header_times(conn, &mut map, noted.chain(self.times_kept.iter().copied()))?;
        bump_change_counter(conn)?;
        if held {
            self.times = Some(map);
        }
        Ok(())
    }

    /// P6-X150: from here to [`Self::release_header_times`] the header times
    /// stay in memory once read. Called by the owner of a transaction it just
    /// opened on this ledger's connection (the sync driver's scan batch):
    /// nothing else can write the row until that transaction ends. Every
    /// payment of a batch used to read, parse and rewrite the whole row, so
    /// the cost of a first scan grew with the square of the wallet's
    /// payments.
    pub fn hold_header_times(&mut self) {
        self.times_held = true;
        self.times = None;
        self.times_kept.clear();
    }

    /// The end of [`Self::hold_header_times`]: the transaction was committed
    /// or rolled back, so the next read takes the stored row again.
    pub fn release_header_times(&mut self) {
        self.times_held = false;
        self.times = None;
        self.times_kept.clear();
    }

    /// All rows of the `utxos` table in `(txid, vout)` order — shared by
    /// [`Ledger::utxos`] and [`Ledger::selectable_utxos`].
    fn utxo_rows(conn: &Connection) -> Result<Vec<UtxoView>, LedgerError> {
        Self::utxo_rows_where(conn, "")
    }

    /// [`Self::utxo_rows`] narrowed by `clause` (a `WHERE` of this module's
    /// own text, or "").
    fn utxo_rows_where(conn: &Connection, clause: &str) -> Result<Vec<UtxoView>, LedgerError> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, spent_by_txid, spent_by_vin, flags, asset_id, asset_amount, asset_unique_id
             FROM utxos {clause} ORDER BY txid, vout",
        ))?;
        let raw: Vec<UtxoListRow> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut rows = Vec::with_capacity(raw.len());
        for (
            txid_bytes,
            vout,
            address,
            amount,
            status,
            height,
            coinbase,
            spent_txid,
            spent_vin,
            flags,
            asset_id,
            asset_amount,
            asset_unique_id,
        ) in raw
        {
            let spent_by = match (spent_txid, spent_vin) {
                (Some(b), Some(v)) => Some((hash_from_bytes(b, "utxos.spent_by_txid")?, v as u32)),
                _ => None,
            };
            rows.push(UtxoView {
                txid: hash_from_bytes(txid_bytes, "utxos.txid")?,
                vout: vout as u32,
                address,
                amount_sat: amount as u64,
                status: TxStatus::parse(&status)
                    .ok_or_else(|| LedgerError::Corrupt(format!("utxos.status {status:?}")))?,
                height: height.map(|h| h as u64),
                is_coinbase: coinbase == 1,
                spent_by,
                flags,
                asset_id,
                asset_amount,
                // `CHECK (asset_unique_id IS NULL OR asset_unique_id >= 0)`
                // makes the widening safe.
                asset_unique_id: asset_unique_id.map(|u| u as u64),
            });
        }
        Ok(rows)
    }

    /// Freeze a coin (user coin control, PLAN §6.3): it may no longer be
    /// selected for spends. A coin the ledger does not track is an error
    /// (freezing an already-spent coin is a harmless no-op).
    pub fn freeze_coin(&self, txid: &Txid, vout: u32) -> Result<(), LedgerError> {
        self.set_frozen(txid, vout, true)
    }

    /// Undo [`Ledger::freeze_coin`].
    pub fn unfreeze_coin(&self, txid: &Txid, vout: u32) -> Result<(), LedgerError> {
        self.set_frozen(txid, vout, false)
    }

    fn set_frozen(&self, txid: &Txid, vout: u32, on: bool) -> Result<(), LedgerError> {
        let conn = self.db.conn();
        conn.execute_cached("BEGIN", [])?;
        let sql = if on {
            "UPDATE utxos SET flags = flags | ?2 WHERE txid = ?1 AND vout = ?3"
        } else {
            "UPDATE utxos SET flags = flags & ?2 WHERE txid = ?1 AND vout = ?3"
        };
        let mask = if on {
            FLAG_FROZEN as i64
        } else {
            (!FLAG_FROZEN) as i64
        };
        let n = conn
            .execute_cached(sql, params![txid.as_bytes().to_vec(), mask, vout as i64])
            .map_err(LedgerError::Sql)?;
        if n == 1 {
            bump_change_counter(conn)?;
            conn.execute_cached("COMMIT", [])?;
            Ok(())
        } else {
            let _ = conn.execute_cached("ROLLBACK", []);
            Err(LedgerError::UnknownCoin(format!(
                "{}:{}",
                txid.to_display_hex(),
                vout
            )))
        }
    }

    // ── event handlers ────────────────────────────────────────────────────

    fn on_seen(
        &self,
        tx: &RawTx,
        peers: u32,
        conn: &Connection,
        id: Option<Txid>,
    ) -> Result<(), LedgerError> {
        if !relevant_on(conn, &self.params, tx)? {
            return Ok(());
        }
        // P6-X162: the scan path passes the id computed once on the bytes
        // as they arrived (Some); cold paths recompute (None). In debug
        // builds every booking proves the carried id belongs to this body.
        let txid = match id {
            Some(carried) => {
                debug_assert_eq!(carried, tx.txid(), "carried txid must match the body");
                carried
            }
            None => tx.txid(),
        };
        let existing = load_tx_row(conn, &txid)?;
        let (status, relay) = match &existing {
            None => {
                let status = if peers >= 2 {
                    TxStatus::Pending
                } else {
                    TxStatus::Unverified
                };
                (status, peers as i64)
            }
            Some(row)
                if matches!(
                    row.status,
                    TxStatus::Confirmed
                        | TxStatus::Final
                        | TxStatus::Instant
                        | TxStatus::Conflicted
                        | TxStatus::Dropped
                ) =>
            {
                // Already mined or terminal: a re-relay is noise and must
                // neither demote the state nor clear the height (PLAN §6.3
                // has no such edge). Only Unverified→Pending is possible.
                return Ok(());
            }
            Some(row) => {
                let promote = matches!(row.status, TxStatus::Unverified) && peers >= 2;
                (
                    if promote {
                        TxStatus::Pending
                    } else {
                        row.status
                    },
                    row.relay_peer_count.max(peers as i64),
                )
            }
        };
        let (amount_in, amount_out, fee) = amounts_for(conn, tx)?;
        if existing.is_none() {
            let now = now_secs();
            insert_tx_row(
                conn,
                &txid,
                &TxInsert {
                    raw: encode_tx(tx)?,
                    status,
                    height: None,
                    block_hash: None,
                    time: now,
                    first_seen: now,
                    amount_in,
                    amount_out,
                    fee,
                    relay,
                },
            )?;
        } else {
            update_tx_row(
                conn,
                &txid,
                &TxUpdate {
                    status,
                    height: None,
                    block_hash: None,
                    time: None,
                    amount_in,
                    amount_out,
                    fee,
                    relay,
                },
            )?;
        }
        upsert_incoming_utxos(conn, &self.params, tx, status, &txid)?;
        if status == TxStatus::Pending {
            sync_utxo_status(conn, &txid, TxStatus::Unverified, TxStatus::Pending)?;
        }
        Ok(())
    }

    fn on_own_broadcast(&self, tx: &RawTx, conn: &Connection) -> Result<(), LedgerError> {
        // Our own broadcast is tracked even when `relevant` would not fire
        // (an inputless future paying an address we do not hold yet).
        let txid = tx.txid();
        let existing = load_tx_row(conn, &txid)?;
        let (status, relay) = match &existing {
            None => (TxStatus::Pending, 0),
            Some(row) if row.status == TxStatus::Unverified => {
                (TxStatus::Pending, row.relay_peer_count)
            }
            Some(row) => (row.status, row.relay_peer_count),
        };
        let (amount_in, amount_out, fee) = amounts_for(conn, tx)?;
        match existing {
            None => {
                let now = now_secs();
                insert_tx_row(
                    conn,
                    &txid,
                    &TxInsert {
                        raw: encode_tx(tx)?,
                        status,
                        height: None,
                        block_hash: None,
                        time: now,
                        first_seen: now,
                        amount_in,
                        amount_out,
                        fee,
                        relay,
                    },
                )?;
            }
            Some(row) if status != row.status => {
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status,
                        height: None,
                        block_hash: None,
                        time: None,
                        amount_in,
                        amount_out,
                        fee,
                        relay,
                    },
                )?;
            }
            Some(_) => {}
        }
        // P6-W7 (P5-FX-RB-R N1): the persistent own marker. `on_seen`
        // grows `relay_peer_count` on ANY existing row, so a re-relayed
        // own row can reach relay ≥ 2 while still Pending and would miss
        // the startup reload's legacy `relay < 2` filter — the marker is
        // what makes the reload read exactly the own-unmined set. One
        // targeted update covers both arms above (a fresh row and an
        // existing one, e.g. the Unverified → Pending promotion); it is
        // idempotent for a re-broadcast.
        conn.execute_cached(
            "UPDATE transactions SET is_own = 1 WHERE txid = ?1",
            params![txid.as_bytes().to_vec()],
        )?;
        upsert_incoming_utxos(conn, &self.params, tx, status, &txid)?;
        // Hold our inputs the moment we broadcast (Fable F7): we
        // authored and signed this tx, so its spends are known valid —
        // the coins it consumes must not stay spendable until the
        // block arrives, or a second `send` would select them again
        // and be rejected. Peer-seen spends keep the mined-only
        // marking (a forged peer relay must not fake-spend our coins).
        // `IS NULL` keeps a re-broadcast idempotent and never clobbers
        // a spend a competing tx already recorded.
        //
        // P6-BADGE-1 (P6-FSHOTS-F2 repro): the hold runs for an `Instant`
        // row too. Since P6-X01 `RecordingBroadcaster` records this event
        // before the broadcast, but a restart's reload or a queued replay
        // can still apply it after peer echoes and a verified IS lock
        // booked the row Pending → Instant. We still authored and signed the tx,
        // so its inputs are held whatever unmined state the row reached —
        // otherwise they stay selectable, `balances` counts them plus the
        // change, and the next `send` picks the same coins again
        // (`tx-txlock-conflict`).
        if matches!(status, TxStatus::Pending | TxStatus::Instant) {
            let spent = txid.as_bytes().to_vec();
            for (vin, input) in tx.inputs.iter().enumerate() {
                let po = input.prev_out;
                conn.execute_cached(
                    "UPDATE utxos SET spent_by_txid = ?1, spent_by_vin = ?2
                     WHERE txid = ?3 AND vout = ?4 AND spent_by_txid IS NULL",
                    params![
                        spent,
                        vin as i64,
                        po.txid.as_bytes().to_vec(),
                        po.vout as i64
                    ],
                )?;
            }
        }
        if status == TxStatus::Pending {
            // The Unverified → Pending utxo status sync stays Pending-only:
            // an `Instant` row already moved its utxo rows Pending → Instant
            // with the lock (on_instant_lock).
            sync_utxo_status(conn, &txid, TxStatus::Unverified, TxStatus::Pending)?;
        }
        Ok(())
    }

    fn on_mined(
        &self,
        tx: &RawTx,
        height: u64,
        block_hash: Hash256,
        conn: &Connection,
        id: Option<Txid>,
    ) -> Result<(), LedgerError> {
        // P6-X162: see [`Self::on_seen`] — carried id in, recompute for
        // cold paths; every booking proves the match in debug builds.
        let txid = match id {
            Some(carried) => {
                debug_assert_eq!(carried, tx.txid(), "carried txid must match the body");
                carried
            }
            None => tx.txid(),
        };
        let existing = load_tx_row(conn, &txid)?;
        // P6-X64b-f1 (C3): the same one check `would_book` runs (the scan
        // path asks it before touching the ledger) — keep them together in
        // `would_book_on`.
        if !would_book_on(conn, &self.params, tx, existing.as_ref())? {
            return Ok(());
        }
        let (amount_in, amount_out, fee) = amounts_for(conn, tx)?;
        // The confirming block's header time, when the SPV layer has
        // recorded it — `transactions.time`'s documented value (spec 05
        // §3.5 time trigger), else the ingest wall clock.
        let block_time = match &self.times {
            Some(map) if self.times_held && !conn.is_autocommit() => map.get(&height).copied(),
            _ => load_header_times(conn)?.get(&height).copied(),
        };
        let bh = block_hash.as_bytes().to_vec();
        match &existing {
            None => {
                let now = now_secs();
                insert_tx_row(
                    conn,
                    &txid,
                    &TxInsert {
                        raw: encode_tx(tx)?,
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        time: block_time.unwrap_or(now),
                        first_seen: now,
                        amount_in,
                        amount_out,
                        fee,
                        relay: 0,
                    },
                )?;
            }
            Some(row)
                if matches!(
                    row.status,
                    TxStatus::Unverified | TxStatus::Pending | TxStatus::Instant
                ) =>
            {
                // Mined beats any unconfirmed state; an Instant tx joins
                // Confirmed here too (PLAN §6.3 "Instant ─(in block)─┘").
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        time: block_time,
                        amount_in,
                        amount_out,
                        fee,
                        relay: row.relay_peer_count,
                    },
                )?;
            }
            Some(row) if row.status == TxStatus::Confirmed => {
                // Re-placed by a reorg (on_reorg owns the rollback side).
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        time: block_time,
                        amount_in,
                        amount_out,
                        fee,
                        relay: row.relay_peer_count,
                    },
                )?;
            }
            Some(row) if row.status == TxStatus::Conflicted => {
                // P6-X79 review C1: a send we marked Conflicted because a
                // competitor was mined, now in a block itself — a reorg
                // swapped the winner's block for one that holds this tx (in
                // a double-spend race the competing blocks each hold one
                // spend; RTM mainnet has no working ChainLocks to stop it).
                // The chain is the proof, as for a Pending tx: Confirmed at
                // this height, its `conflicted-by:` note cleared, and its
                // outputs (Conflicted since `on_conflict`) back to Pending so
                // `upsert_mined_utxos` below books them Confirmed. The
                // override below then takes its inputs back, and the loser
                // loop marks the old winner (Pending since the reorg)
                // Conflicted. Without this the payment that confirmed read
                // Conflicted for good and its change counted nowhere.
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        time: block_time,
                        amount_in,
                        amount_out,
                        fee,
                        relay: row.relay_peer_count,
                    },
                )?;
                conn.execute_cached(
                    "UPDATE transactions SET memo = NULL
                     WHERE txid = ?1 AND memo LIKE 'conflicted-by:%'",
                    params![txid.as_bytes().to_vec()],
                )?;
                sync_utxo_status(conn, &txid, TxStatus::Conflicted, TxStatus::Pending)?;
            }
            // Final and Dropped: untouched by a re-announcement. A mined tx
            // we already called dropped is anomalous (it aged out) — leaving
            // it alone is the §6.3-conservative choice.
            Some(_) => {}
        }

        // P6-X79: the unmined txs that hold one of this tx's inputs, read
        // before the override below takes the marks over. They lost a
        // double spend the chain has now settled. P6-X162: the txid was
        // computed once above — carry it.
        let losers = unmined_holders_on(conn, tx, &txid)?;

        // Mark our coins as spent by this tx. A mined spend is the final
        // record, so it OVERRIDES any unmined hold: a tx still Unverified,
        // Pending or Instant (height NULL) holds its inputs on faith, and
        // the chain proves which spend actually landed — leaving the
        // loser's hold in place would keep the coin unmarkable until a
        // conflict/drop then wiped the winner's mark (P3-H5-R finding 1).
        // The same-tx clause keeps a re-mine after a reorg idempotent.
        // A hold by ANOTHER mined tx (height NOT NULL) is left alone —
        // that is the reorg case on_reorg owns: it rolls the old winner
        // back to Pending (height NULL) before a competing mined tx can
        // land, at which point this override takes over.
        let spent = txid.as_bytes().to_vec();
        for (vin, input) in tx.inputs.iter().enumerate() {
            let po = input.prev_out;
            conn.execute_cached(
                "UPDATE utxos SET spent_by_txid = ?1, spent_by_vin = ?2
                 WHERE txid = ?3 AND vout = ?4
                   AND (spent_by_txid IS NULL
                        OR spent_by_txid = ?1
                        OR (SELECT t.height FROM transactions t
                            WHERE t.txid = utxos.spent_by_txid) IS NULL)",
                params![
                    spent,
                    vin as i64,
                    po.txid.as_bytes().to_vec(),
                    po.vout as i64
                ],
            )?;
        }
        // P6-X79 (delta fix-a1, the refuter's shape): each loser is
        // `Conflicted` now, in this same savepoint — not after the 48 h
        // drop, and not by a second apply that a crash could lose (after the
        // override no read finds the loser any more). `on_conflict` releases
        // the inputs it still holds (the winner's marks stay), and its
        // change counts nowhere. Children of the loser's change are not
        // cascaded: they drop after 48 h as before.
        for loser in &losers {
            self.on_conflict(loser, &txid, conn)?;
        }
        // A mined send is no longer a reported double spend (a reorg that
        // rolls it back to Pending must not hide its change).
        conn.execute_cached(
            "UPDATE transactions SET memo = NULL WHERE txid = ?1 AND memo = ?2",
            params![spent, CONFLICT_REPORTED_MEMO],
        )?;
        upsert_mined_utxos(conn, &self.params, tx, height, &txid)?;
        refresh_coinbase_flags(conn, self.chain.tip_height)?;
        Ok(())
    }

    fn on_tip(
        &self,
        height: u64,
        pow_verified_through: u64,
        chainlocked_height: Option<u64>,
        conn: &Connection,
    ) -> Result<ChainContext, LedgerError> {
        let chain = ChainContext {
            tip_height: Some(height),
            pow_verified_through,
            chainlocked_height,
        };
        save_chain(conn, &chain)?;

        // Coinbase/smartnode rewards may have matured (or lost confirmations
        // relative to a reorg'd tip): recompute the Immature flags (§5.10
        // "maturity is recomputed from the new heights").
        refresh_coinbase_flags(conn, Some(height))?;

        // Final rule (PLAN §5.13): depth ≥ 6 with the PoW frontier covering
        // the 6th confirmation, or a ChainLock at/above the tx's height.
        // P6-V41c (finding 069 item 6): `status = 'Confirmed'` alone reads
        // through the v5 partial index `idx_transactions_confirmed` (the
        // `height IS NOT NULL` term made SQLite walk every mined row of
        // `idx_transactions_height` instead); an unmined row is skipped here.
        let mut stmt = conn.prepare_cached(TIP_CONFIRMED_SQL)?;
        let rows: Vec<(Vec<u8>, Option<i64>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        // P7-S8-7 (item 2): a spending tx that turns Final drops its coin
        // out of the watch set's second arm — the counter must move.
        let mut finalized = false;
        for (txid_bytes, h) in rows {
            let Some(h) = h else { continue };
            let h = h as u64;
            let confs = height.saturating_sub(h) + 1;
            let pow_ok = confs >= FINALITY_DEPTH
                && pow_verified_through >= h.saturating_add(FINALITY_DEPTH - 1);
            let cl_ok = chainlocked_height.is_some_and(|cl| cl >= h);
            if pow_ok || cl_ok {
                let n = conn.execute_cached(
                    "UPDATE transactions SET status = 'Final' WHERE txid = ?1",
                    params![txid_bytes],
                )?;
                conn.execute_cached(
                    "UPDATE utxos SET status = 'Final' WHERE txid = ?1 AND status = 'Confirmed'",
                    params![txid_bytes],
                )?;
                finalized = finalized || n > 0;
            }
        }
        if finalized {
            bump_utxo_change_counter(conn)?;
        }
        Ok(chain)
    }

    fn on_instant_lock(&self, txid: &Txid, conn: &Connection) -> Result<(), LedgerError> {
        let row = load_tx_row(conn, txid)?
            .ok_or_else(|| LedgerError::UnknownTx(txid.to_display_hex()))?;
        match row.status {
            // The normal path (PLAN §6.3): Pending → Instant.
            TxStatus::Pending => {
                set_tx_status(conn, txid, TxStatus::Instant)?;
                sync_utxo_status(conn, txid, TxStatus::Pending, TxStatus::Instant)?;
            }
            // The lock arrived after a block already booked the tx (a
            // verified lock can lag the merkle proof): record the lock
            // fact only — no transition, the status stays Confirmed/Final
            // (P6-BADGE-1).
            TxStatus::Confirmed | TxStatus::Final => {}
            other => {
                return Err(LedgerError::InvalidTransition {
                    from: other,
                    to: TxStatus::Instant,
                    via: "InstantLocked",
                });
            }
        }
        set_instant_locked(conn, txid)?;
        Ok(())
    }

    fn on_reorg(&self, fork_height: u64, conn: &Connection) -> Result<ChainContext, LedgerError> {
        // 1. Every mined tx above the fork point, whatever its state
        //    (Confirmed, Final, Instant — a reorg never goes past a
        //    ChainLock, so a ChainLock'd Final tx is never above the fork).
        let mut stmt = conn.prepare_cached(
            "SELECT txid FROM transactions WHERE height IS NOT NULL AND height > ?1",
        )?;
        let rolled: Vec<Vec<u8>> = stmt
            .query_map([fork_height as i64], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        // 2. Deliberately do NOT un-spend the coins these txs consumed
        //    (Fable F7 companion rule). A rolled-back tx was proven mined
        //    once — it is a valid, signed tx — so it returns to Pending
        //    STILL holding its inputs: releasing them now would make the
        //    coins selectable by a second send while the original tx may
        //    re-mine. The coins settle later — the tx re-mines (its spend
        //    stands; on_mined is idempotent) or a conflicting tx mined in
        //    the new branch lands on_conflict / on_drop, which releases
        //    them.

        // 3. Roll the txs back to Pending (height/block_hash cleared).
        conn.execute_cached(
            "UPDATE transactions SET status = 'Pending', height = NULL, block_hash = NULL
             WHERE height IS NOT NULL AND height > ?1",
            [fork_height as i64],
        )?;
        // 4. Roll back the coins those txs created.
        for txid_bytes in &rolled {
            conn.execute_cached(
                "UPDATE utxos SET status = 'Pending', height = NULL
                 WHERE txid = ?1 AND status IN ('Confirmed', 'Final', 'Instant')",
                params![txid_bytes],
            )?;
        }
        // P7-S8-7 (item 2): a rolled tx that was Final is not Final any
        // more — its coin (still marked by it, step 2) returns to the
        // watch set's second arm. Rolling non-Final txs alone changes
        // nothing; the counter moves whenever any row rolls.
        if !rolled.is_empty() {
            bump_utxo_change_counter(conn)?;
        }

        // 4b. Prune recorded header times above the fork point: they belong
        //     to the abandoned branch, and their clock must not keep
        //     `now` (and a time trigger) ahead of the new chain.
        let mut header_times = load_header_times(conn)?;
        header_times.retain(|&h, _| h <= fork_height);
        save_header_times(conn, &mut header_times, std::iter::empty())?;

        // 5. Chain context: the new chain extends from the fork point, so
        //    until the next Tip the tip is at best the fork point itself
        //    and every header above it is unverified again.
        let cur = self.chain;
        let new = ChainContext {
            tip_height: match cur.tip_height {
                Some(t) => Some(t.min(fork_height)),
                None => Some(fork_height),
            },
            pow_verified_through: cur.pow_verified_through.min(fork_height),
            chainlocked_height: cur.chainlocked_height,
        };
        save_chain(conn, &new)?;

        // 6. Maturity recomputes from the new heights (§5.10): the tip may
        //    now sit below a coinbase coin's 101st confirmation.
        refresh_coinbase_flags(conn, new.tip_height)?;
        Ok(new)
    }

    fn on_conflict(&self, txid: &Txid, by: &Txid, conn: &Connection) -> Result<(), LedgerError> {
        let row = load_tx_row(conn, txid)?
            .ok_or_else(|| LedgerError::UnknownTx(txid.to_display_hex()))?;
        let allowed = matches!(
            row.status,
            TxStatus::Unverified | TxStatus::Pending | TxStatus::Instant
        );
        if !allowed {
            return Err(LedgerError::InvalidTransition {
                from: row.status,
                to: TxStatus::Conflicted,
                via: "Conflict",
            });
        }
        set_tx_status(conn, txid, TxStatus::Conflicted)?;
        conn.execute_cached(
            "UPDATE transactions SET memo = ?2 WHERE txid = ?1",
            params![
                txid.as_bytes().to_vec(),
                format!("conflicted-by:{}", by.to_display_hex())
            ],
        )?;
        // Release the inputs this tx held (Fable F7): it lost, so its
        // spends no longer stand and the coins become usable again by the
        // winning — or a later — tx. If a mined competitor already took
        // the mark over (P3-H5-F1), the row no longer matches this txid
        // and the winner's mark survives untouched.
        conn.execute_cached(
            "UPDATE utxos SET spent_by_txid = NULL, spent_by_vin = NULL
             WHERE spent_by_txid = ?1",
            params![txid.as_bytes().to_vec()],
        )?;
        sync_utxo_status(conn, txid, row.status, TxStatus::Conflicted)?;
        Ok(())
    }

    fn on_drop(&self, txid: &Txid, conn: &Connection) -> Result<(), LedgerError> {
        let row = load_tx_row(conn, txid)?
            .ok_or_else(|| LedgerError::UnknownTx(txid.to_display_hex()))?;
        let allowed = matches!(
            row.status,
            TxStatus::Unverified | TxStatus::Pending | TxStatus::Instant
        );
        if !allowed {
            return Err(LedgerError::InvalidTransition {
                from: row.status,
                to: TxStatus::Dropped,
                via: "Dropped",
            });
        }
        set_tx_status(conn, txid, TxStatus::Dropped)?;
        conn.execute_cached(
            "UPDATE transactions SET memo = ?2 WHERE txid = ?1",
            params![txid.as_bytes().to_vec(), "dropped: 48 h unseen"],
        )?;
        // Release the inputs this tx held (Fable F7): it aged out of the
        // mempool, so its spends no longer stand and the coins become
        // usable again.
        conn.execute_cached(
            "UPDATE utxos SET spent_by_txid = NULL, spent_by_vin = NULL
             WHERE spent_by_txid = ?1",
            params![txid.as_bytes().to_vec()],
        )?;
        sync_utxo_status(conn, txid, row.status, TxStatus::Dropped)?;
        Ok(())
    }

    /// [`LedgerEvent::OwnBroadcastUndone`]: remove a provisional own row
    /// the network provably never took. A no-op unless the row is still
    /// own, `Pending`, unmined, unrelayed and unspent (see the event).
    fn on_own_undone(&self, txid: &Txid, conn: &Connection) -> Result<(), LedgerError> {
        let id = txid.as_bytes().to_vec();
        let provisional: bool = conn.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM transactions t
                 WHERE t.txid = ?1 AND t.is_own = 1 AND t.status = 'Pending'
                   AND t.height IS NULL AND t.relay_peer_count = 0
                   AND NOT EXISTS (SELECT 1 FROM utxos u
                       WHERE u.txid = t.txid AND u.spent_by_txid IS NOT NULL))",
            params![id],
            |r| r.get(0),
        )?;
        if !provisional {
            return Ok(());
        }
        // Release the inputs it held, then drop its outputs and the row.
        conn.execute_cached(
            "UPDATE utxos SET spent_by_txid = NULL, spent_by_vin = NULL
             WHERE spent_by_txid = ?1",
            params![id],
        )?;
        conn.execute_cached("DELETE FROM utxos WHERE txid = ?1", params![id])?;
        conn.execute_cached("DELETE FROM transactions WHERE txid = ?1", params![id])?;
        // P7-S8-7 (item 2): the dropped coin rows leave the watch set.
        bump_utxo_change_counter(conn)?;
        Ok(())
    }

    // ── balance helpers ───────────────────────────────────────────────────

    /// Is this unconfirmed coin our own change? The tx must spend one of our
    /// coins (so it is ours) and the output must land on an internal-chain
    /// (change) address (PLAN §6.5: chain 1 = internal).
    fn is_own_change(&self, row: &UtxoView, conn: &Connection) -> Result<bool, LedgerError> {
        let chain: Option<i64> = conn
            .query_row_cached(
                "SELECT chain FROM addresses WHERE address = ?1",
                params![row.address],
                |r| r.get(0),
            )
            .optional()?;
        if chain != Some(1) {
            return Ok(false);
        }
        let raw: Vec<u8> = conn
            .query_row_cached(
                "SELECT raw FROM transactions WHERE txid = ?1",
                params![row.txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| LedgerError::Corrupt("own-change tx row missing raw".into()))?;
        let tx = decode_tx(&raw)?;
        for input in &tx.inputs {
            let held: bool = conn.query_row_cached(
                "SELECT EXISTS(SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2)",
                params![
                    input.prev_out.txid.as_bytes().to_vec(),
                    input.prev_out.vout as i64
                ],
                |r| r.get(0),
            )?;
            if held {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`Self::is_own_change`] with the per-row SQL replaced by the sets
    /// [`Self::balances`] loads once per call (Fable 033): `change_addrs`
    /// the internal-chain addresses, `held` every tracked coin's outpoint,
    /// `tx_meta` each tx's stored time + raw body. Same rule — the coin is
    /// ours when its tx consumes a tracked coin and lands on chain 1; a
    /// missing/undecodable raw body is a corrupt error either way.
    fn is_own_change_inmem(
        &self,
        row: &UtxoView,
        change_addrs: &HashSet<String>,
        tx_meta: &HashMap<Vec<u8>, (i64, Option<Vec<u8>>)>,
        held: &HashSet<(Vec<u8>, i64)>,
    ) -> Result<bool, LedgerError> {
        if !change_addrs.contains(&row.address) {
            return Ok(false);
        }
        let Some(raw) = tx_meta
            .get(&row.txid.as_bytes().to_vec())
            .and_then(|(_, r)| r.as_ref())
        else {
            return Err(LedgerError::Corrupt("own-change tx row missing raw".into()));
        };
        let tx = decode_tx(raw)?;
        Ok(tx.inputs.iter().any(|input| {
            held.contains(&(
                input.prev_out.txid.as_bytes().to_vec(),
                input.prev_out.vout as i64,
            ))
        }))
    }
}

/// May this coin count toward Available? Non-coinbase coins always can;
/// coinbase/smartnode rewards only at [`COINBASE_SPENDABLE_CONFIRMATIONS`]
/// confirmations (PLAN §5.13, [`coinbase_spendable`]). An unmined coinbase
/// row (a fake) never matures.
pub fn is_mature(row: &UtxoView, tip: Option<u64>) -> bool {
    if !row.is_coinbase {
        return true;
    }
    let Some(h) = row.height else {
        return false;
    };
    let Some(t) = tip else {
        return false;
    };
    coinbase_spendable(h, t)
}

/// The display state of one type-7 lock output (P4-B1-F3): the outcome of
/// the shared maturity rule (see [`future_mature`]) plus the two inputs it
/// ran on — the confirmed time and `effective_now`. `Ledger::future_lock`
/// is the single producer, so `future list`'s spendable flag and countdown
/// (`blocks_left`/`seconds_left`) are computed from exactly the values the
/// ledger used — the rule is never re-implemented outside this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FutureLockState {
    /// Either trigger has fired (the one rule).
    pub spendable: bool,
    /// The confirming block's recorded header time when known, else the
    /// stored tx time (a mined row's `transactions.time`; a pending row's
    /// relay time — its spendable is always `false` either way).
    pub confirmed_time: Option<i64>,
    /// The `effective_now` the rule ran against.
    pub now: i64,
}

/// The ONE rule a type-7 lock output matures by (Core `validateFutureCoin`,
/// `tx_verify.cpp:101`; spec 05 §3.5) — used by both the balances
/// (`Ledger::future_unlocked`) and coin selection
/// ([`Ledger::selectable_utxos`]):
/// - block trigger: `(tip + 1) - height >= maturity` — the spend lands in
///   the next block, so `tip + 1` is the spec's `spendHeight` (one block
///   less strict than the old `tip - height` check);
/// - time trigger: `now - confirmed_time >= lock_time` (seconds), with
///   `confirmed_time` the confirming block's header time and
///   `now` = `effective_now`;
/// - a trigger with `-1` is disabled; both disabled ⇒ never spendable.
///
/// Callers pass `height` only for mined rows; a missing tip keeps the block
/// trigger off (an unconfirmed output is never spendable).
pub fn future_mature(
    payload: &FutureTx,
    height: u64,
    tip: Option<u64>,
    confirmed_time: Option<i64>,
    now: i64,
) -> bool {
    let block = payload.maturity >= 0
        && tip
            .is_some_and(|t| t.saturating_add(1).saturating_sub(height) >= payload.maturity as u64);
    let time = payload.lock_time >= 0
        && confirmed_time.is_some_and(|ct| now.saturating_sub(ct) >= payload.lock_time as i64);
    block || time
}

/// `now` for the time trigger (spec 05 §3.5 `adjustedNow`): the wall clock,
/// capped by the newest recorded header time — never earlier than both
/// clocks agree. With no recorded headers (or all pruned by a reorg) this is
/// the wall clock, i.e. today's behaviour; once the SPV layer records a
/// mocked chain's headers (regtest `setmocktime`) the cap leads the trigger.
fn effective_now(headers: &BTreeMap<u64, i64>) -> i64 {
    let wall = now_secs();
    headers
        .values()
        .max()
        .copied()
        .map_or(wall, |t| wall.min(t))
}

/// Settings key holding the recorded header times: `height:time` pairs,
/// comma-joined in ascending height (see [`load_header_times`]).
const HEADER_TIMES_KEY: &str = "ledger.header_times";

/// The persisted change-counter key (P6-A2f). A monotonic counter bumped by
/// every committed ledger mutation; readers cache derived state (rl-core's
/// `history` utxo maps) keyed by it — unchanged counter means the cached
/// maps are still valid. Public since P6-V41a: the sync driver's
/// watch-set cache reads it in the same cached statement as its other key
/// parts (one prepared read per batch instead of a fresh build).
pub const CHANGE_COUNTER_KEY: &str = "ledger.change_counter";

/// P7-S8-7 (item 2): the settings key of the UTXO change counter. A
/// monotonic counter bumped ONLY when the watch set's membership — the
/// outpoints [`Ledger::watched_outpoints_on`] returns — can change:
/// - a coin row is added (a received coin, `upsert_incoming_utxos` /
///   `upsert_mined_utxos`) or removed (`on_own_undone`);
/// - a spending tx becomes `Final` (`on_tip`: its coin leaves the
///   "spending tx not Final" arm);
/// - a reorg rolls mined txs back (`on_reorg`: a rolled `Final` spender
///   is not Final any more, so its coin is watched again).
///
/// Nothing else moves it: holding or releasing a spend (`spent_by` set
/// or cleared by `on_mined` / `on_conflict` / `on_drop` / `on_own_undone`)
/// only moves a coin between the two arms — it stays watched either way
/// (a not-yet-Final spender keeps its coin in the second arm; a cleared
/// mark returns it to the unspent arm); status flips that are not a
/// Final transition (`on_instant_lock`, `sync_utxo_status`), flags
/// (frozen, immature), header times and the chain context likewise leave
/// the outpoint set byte-identical. That is what lets a scan batch that
/// books a payment but adds no coin, no address and no spender keep the
/// driver's cached watch set (`watch_cache` in rl-core) instead of
/// rebuilding it: the general [`CHANGE_COUNTER_KEY`] counter bumps on
/// every applied event (and on every batch's recorded header times), so
/// keyed on it the cache would miss on exactly those batches.
pub const UTXO_CHANGE_COUNTER_KEY: &str = "ledger.utxo_change_counter";

/// The recorded header times (height → nTime), persisted in `settings` so a
/// fresh process (every CLI call is one) sees what the sync process
/// recorded.
fn load_header_times(conn: &Connection) -> Result<BTreeMap<u64, i64>, LedgerError> {
    let Some(value) = header_times_value(conn)? else {
        return Ok(BTreeMap::new());
    };
    let mut map = BTreeMap::new();
    for pair in value.split(',').filter(|s| !s.is_empty()) {
        let (h, t) = header_time_pair(pair)?;
        map.insert(h, t);
    }
    Ok(map)
}

/// [`load_header_times`]'s newest entry alone (the stored pairs are in
/// height order, so it is the last one); empty when none is recorded.
fn load_newest_header_time(conn: &Connection) -> Result<BTreeMap<u64, i64>, LedgerError> {
    let value = header_times_value(conn)?.unwrap_or_default();
    match value.rsplit(',').find(|s| !s.is_empty()) {
        Some(pair) => Ok(BTreeMap::from([header_time_pair(pair)?])),
        None => Ok(BTreeMap::new()),
    }
}

/// The stored header-times text.
fn header_times_value(conn: &Connection) -> Result<Option<String>, LedgerError> {
    Ok(conn
        .query_row_cached(
            "SELECT value FROM settings WHERE key = ?1",
            params![HEADER_TIMES_KEY],
            |r| r.get(0),
        )
        .optional()?)
}

/// One stored `height:time` pair.
fn header_time_pair(pair: &str) -> Result<(u64, i64), LedgerError> {
    let (h, t) = pair
        .split_once(':')
        .ok_or_else(|| LedgerError::Corrupt(format!("header_times entry {pair:?}")))?;
    let h = h
        .parse()
        .map_err(|_| LedgerError::Corrupt(format!("header_times height {pair:?}")))?;
    let t = t
        .parse()
        .map_err(|_| LedgerError::Corrupt(format!("header_times time {pair:?}")))?;
    Ok((h, t))
}

/// Persist the recorded header times, pruned to the bounded set (P4-B1-F2
/// decision 2): the heights where a wallet tx is mined (their confirming
/// block times feed the time trigger) plus the newest entry (the
/// `effective_now` cap). `keep` holds heights the caller just recorded and
/// must survive this save even though their `Mined` has not landed yet
/// (see [`Ledger::note_header_times`]). On a long scan or a live tip the
/// stored row stays O(wallet txs), not O(chain length); a reorg's
/// `retain(h <= fork)` runs first, so abandoned heights are never kept.
/// `times` is left as stored (pruned).
fn save_header_times(
    conn: &Connection,
    times: &mut BTreeMap<u64, i64>,
    keep: impl Iterator<Item = u64>,
) -> Result<(), LedgerError> {
    let mined: std::collections::HashSet<u64> = {
        let mut stmt = conn
            .prepare_cached("SELECT DISTINCT height FROM transactions WHERE height IS NOT NULL")?;
        stmt.query_map([], |r| r.get::<_, i64>(0))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?
            .into_iter()
            .map(|h| h as u64)
            .collect()
    };
    let keep: std::collections::HashSet<u64> = keep.collect();
    let newest = times.keys().max().copied();
    times.retain(|h, _| mined.contains(h) || Some(*h) == newest || keep.contains(h));
    let value = times
        .iter()
        .map(|(h, t)| format!("{h}:{t}"))
        .collect::<Vec<_>>()
        .join(",");
    conn.execute_cached(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![HEADER_TIMES_KEY, value],
    )?;
    Ok(())
}

// ── shared SQL helpers ────────────────────────────────────────────────────

/// P6-X64b-f1 (C3): the one "would this `Mined` apply of `tx` book
/// anything?" check — true when the ledger already holds `existing` (an
/// unmined own send, or an earlier apply in the same scan batch) or the tx
/// is `relevant` to the wallet.
///
/// [`Ledger::would_book`] and `Ledger::on_mined`'s early return must both
/// keep running this ONE check: the former lets the scan path skip the
/// apply entirely for a bloom false positive, the latter returns before
/// paying for amounts, header times and the row write. If the two ever
/// disagreed, the scan path would skip booking a real wallet tx or pay
/// full-apply cost for a false positive.
fn would_book_on(
    conn: &Connection,
    params: &Params,
    tx: &RawTx,
    existing: Option<&TxRow>,
) -> Result<bool, LedgerError> {
    if existing.is_some() {
        return Ok(true);
    }
    relevant_on(conn, params, tx)
}

/// Is this tx relevant? It pays one of our addresses, or spends one of our
/// outpoints.
fn relevant_on(conn: &Connection, params: &Params, tx: &RawTx) -> Result<bool, LedgerError> {
    for out in &tx.outputs {
        if let Some(addr) = output_address(&out.script, params) {
            let known: bool = conn.query_row_cached(
                "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
                params![addr],
                |r| r.get(0),
            )?;
            if known {
                return Ok(true);
            }
        }
    }
    for input in &tx.inputs {
        let held: bool = conn.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2)",
            params![
                input.prev_out.txid.as_bytes().to_vec(),
                input.prev_out.vout as i64
            ],
            |r| r.get(0),
        )?;
        if held {
            return Ok(true);
        }
    }
    Ok(false)
}

/// P6-X79: the `transactions.memo` of an own send a peer reported as a
/// double spend ([`Ledger::note_conflict_reported`]).
const CONFLICT_REPORTED_MEMO: &str = "conflict-reported";

/// P6-X79: [`Ledger::conflict_reported`] on a connection.
fn conflict_reported_on(conn: &Connection, txid: &Txid) -> Result<bool, LedgerError> {
    Ok(conn.query_row_cached(
        "SELECT EXISTS(SELECT 1 FROM transactions
                       WHERE txid = ?1 AND memo = ?2 AND status = 'Pending')",
        params![txid.as_bytes().to_vec(), CONFLICT_REPORTED_MEMO],
        |r| r.get(0),
    )?)
}

/// P6-X79: [`Ledger::unmined_holders`] on a connection — for each input of
/// `tx`, the tx other than `tx` whose hold (`spent_by_txid`) is on that
/// coin, when that tx is unmined (`Unverified`, `Pending` or `Instant`,
/// height NULL). A coin held by a mined tx is the reorg case `on_reorg`
/// owns, so it is not listed. Distinct, in input order.
fn unmined_holders_on(conn: &Connection, tx: &RawTx, me: &Txid) -> Result<Vec<Txid>, LedgerError> {
    let me = me.as_bytes().to_vec();
    let mut out: Vec<Txid> = Vec::new();
    for input in &tx.inputs {
        let po = input.prev_out;
        let holder: Option<Vec<u8>> = conn
            .query_row_cached(
                "SELECT u.spent_by_txid FROM utxos u
                 JOIN transactions t ON t.txid = u.spent_by_txid
                 WHERE u.txid = ?1 AND u.vout = ?2 AND u.spent_by_txid != ?3
                   AND t.height IS NULL
                   AND t.status IN ('Unverified', 'Pending', 'Instant')",
                params![po.txid.as_bytes().to_vec(), po.vout as i64, me],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(b) = holder {
            let id = hash_from_bytes(b, "utxos.spent_by_txid")?;
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    Ok(out)
}

fn hash_from_bytes(b: Vec<u8>, what: &str) -> Result<Txid, LedgerError> {
    match b.try_into() {
        Ok(arr) => Ok(Txid::from_stored(arr)),
        Err(_) => Err(LedgerError::Corrupt(format!("{what} must be 32 bytes"))),
    }
}

/// The persisted change counter (P6-A2f): a monotonic number bumped by
/// every committed ledger mutation, so a reader (rl-core's `history`) can
/// key its cached utxo maps on it — an unchanged counter means the cached
/// maps still reflect the committed rows. A fresh ledger has no `settings`
/// row yet and reads as `0`.
pub fn change_counter(conn: &Connection) -> Result<u64, LedgerError> {
    let value: Option<String> = conn
        .query_row_cached(
            "SELECT value FROM settings WHERE key = ?1",
            params![CHANGE_COUNTER_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let Some(value) = value else {
        return Ok(0);
    };
    value
        .parse::<u64>()
        .map_err(|_| LedgerError::Corrupt(format!("change counter {value:?}")))
}

/// Bump the persisted change counter by one (atomic upsert-increment).
/// Called inside the mutation's own transaction just before `COMMIT`, so
/// the bump commits atomically with the mutation it tracks: a reader that
/// sees the new counter also sees the mutated rows (WAL snapshot).
fn bump_change_counter(conn: &Connection) -> Result<(), LedgerError> {
    // P6-V41a: cached on the connection — it runs once per applied event.
    conn.prepare_cached(
        "INSERT INTO settings (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET
             value = CAST(value AS INTEGER) + 1",
    )?
    .execute(params![CHANGE_COUNTER_KEY])?;
    Ok(())
}

/// P7-S8-7 (item 2): the persisted UTXO change counter — read as a
/// `settings` string like [`change_counter`] (`0` on a fresh ledger).
/// Public: rl-core's watch-set cache reads it in one cached statement
/// with its other key parts.
pub fn utxo_change_counter(conn: &Connection) -> Result<u64, LedgerError> {
    let value: Option<String> = conn
        .query_row_cached(
            "SELECT value FROM settings WHERE key = ?1",
            params![UTXO_CHANGE_COUNTER_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let Some(value) = value else {
        return Ok(0);
    };
    value
        .parse::<u64>()
        .map_err(|_| LedgerError::Corrupt(format!("utxo change counter {value:?}")))
}

/// P7-S8-7 (item 2): bump the UTXO change counter by one — the same
/// atomic upsert-increment as [`bump_change_counter`], on
/// [`UTXO_CHANGE_COUNTER_KEY`]. Called inside the mutation's own
/// transaction (see the key's rule for when that is).
fn bump_utxo_change_counter(conn: &Connection) -> Result<(), LedgerError> {
    conn.prepare_cached(
        "INSERT INTO settings (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET
             value = CAST(value AS INTEGER) + 1",
    )?
    .execute(params![UTXO_CHANGE_COUNTER_KEY])?;
    Ok(())
}

/// Back-fill `asset_amount` / `asset_unique_id` on asset rows predating
/// migration v3 (P4-B2-1): migration v3 adds both columns as `NULL`, and
/// receiving fills them from now on ([`upsert_incoming_utxos`]). A pre-v3
/// row is read back from its stored raw tx and re-parsed. A row whose raw
/// is missing or does not decode fails the open — the ledger never keeps
/// an asset balance it cannot re-derive from its own data. No-op when
/// there is nothing to fill (the fresh-wallet case).
fn backfill_asset_rows(conn: &Connection) -> Result<(), LedgerError> {
    let pending: Vec<(Vec<u8>, i64)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT txid, vout FROM utxos
             WHERE asset_id IS NOT NULL AND asset_amount IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (txid_bytes, vout) in pending {
        let txid = hash_from_bytes(txid_bytes, "utxos.txid")?;
        let raw: Vec<u8> = conn
            .query_row_cached(
                "SELECT raw FROM transactions WHERE txid = ?1",
                params![txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| LedgerError::Corrupt(format!("tx {txid} has no stored raw")))?;
        let tx = RawTx::decode(&mut Decoder::new(&raw))
            .map_err(|e| LedgerError::Corrupt(format!("tx {txid} raw does not decode: {e}")))?;
        let out = tx
            .outputs
            .get(vout as usize)
            .ok_or_else(|| LedgerError::Corrupt(format!("tx {txid} has no output {vout}")))?;
        let t = Script::new(out.script.clone())
            .asset_transfer()
            .map_err(|e| {
                LedgerError::Corrupt(format!("tx {txid}:{vout} is not an asset output: {e}"))
            })?;
        conn.execute_cached(
            "UPDATE utxos SET asset_amount = ?3, asset_unique_id = ?4
             WHERE txid = ?1 AND vout = ?2",
            params![
                txid.as_bytes().to_vec(),
                vout,
                t.amount,
                t.unique_id.map(|u| u as i64)
            ],
        )?;
    }
    Ok(())
}

fn load_tx_row(conn: &Connection, txid: &Txid) -> Result<Option<TxRow>, LedgerError> {
    let row: Option<(String, i64)> = conn
        .query_row_cached(
            "SELECT status, relay_peer_count FROM transactions WHERE txid = ?1",
            params![txid.as_bytes().to_vec()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(status, relay)| {
        // Unparseable status on disk: treat as the safest untrusted state
        // rather than failing every later event.
        let status = TxStatus::parse(&status).unwrap_or(TxStatus::Unverified);
        TxRow {
            status,
            relay_peer_count: relay,
        }
    }))
}

fn insert_tx_row(conn: &Connection, txid: &Txid, v: &TxInsert) -> Result<(), LedgerError> {
    conn.execute_cached(
        "INSERT INTO transactions (txid, raw, status, height, block_hash, time, amount_in_sat, amount_out_sat, fee_sat, relay_peer_count, first_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            txid.as_bytes().to_vec(),
            v.raw.clone(),
            v.status.db(),
            v.height,
            v.block_hash.clone(),
            v.time,
            v.amount_in as i64,
            v.amount_out as i64,
            v.fee as i64,
            v.relay,
            v.first_seen
        ],
    )?;
    Ok(())
}

fn update_tx_row(conn: &Connection, txid: &Txid, v: &TxUpdate) -> Result<(), LedgerError> {
    conn.execute_cached(
        "UPDATE transactions SET status = ?2, height = ?3, block_hash = ?4,
           amount_in_sat = ?5, amount_out_sat = ?6, fee_sat = ?7, relay_peer_count = ?8,
           time = COALESCE(?9, time)
         WHERE txid = ?1",
        params![
            txid.as_bytes().to_vec(),
            v.status.db(),
            v.height,
            v.block_hash.clone(),
            v.amount_in as i64,
            v.amount_out as i64,
            v.fee as i64,
            v.relay,
            v.time
        ],
    )?;
    Ok(())
}

fn amounts_for(conn: &Connection, tx: &RawTx) -> Result<(u64, u64, u64), LedgerError> {
    let amount_out: u64 = tx.outputs.iter().map(|o| o.value).sum();
    let mut amount_in = 0u64;
    for input in &tx.inputs {
        let amt: Option<i64> = conn
            .query_row_cached(
                "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                params![
                    input.prev_out.txid.as_bytes().to_vec(),
                    input.prev_out.vout as i64
                ],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(a) = amt {
            amount_in = amount_in.saturating_add(a as u64);
        }
    }
    Ok((amount_in, amount_out, amount_in.saturating_sub(amount_out)))
}

/// P6-X81 (dust): an incoming payment of at most [`DUST_LIMIT_SATS`] sats
/// cannot pay the fee of moving itself at the wallet's default rate — the
/// existing uneconomic rule, not a new threshold — so it is booked frozen
/// ([`FLAG_FROZEN`]): sends and the default consolidation never move it on
/// its own, and the Dust list under Tools can unfreeze it or sweep it alone.
///
/// Own change is never dust: a tx spending a coin this wallet tracks pays
/// itself (the output to our address is change), and coinbase, asset,
/// future-locked and immature outputs keep their own semantics.
fn freeze_dust_on_incoming(
    conn: &Connection,
    tx: &RawTx,
    flags: u32,
    is_coinbase: bool,
    value: u64,
) -> Result<u32, LedgerError> {
    if is_coinbase
        || flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) != 0
        || value > DUST_LIMIT_SATS
    {
        return Ok(flags);
    }
    for input in &tx.inputs {
        let tracked: bool = conn.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2)",
            params![
                input.prev_out.txid.as_bytes().to_vec(),
                input.prev_out.vout as i64
            ],
            |r| r.get(0),
        )?;
        if tracked {
            return Ok(flags);
        }
    }
    Ok(flags | FLAG_FROZEN)
}

/// Record the outputs of `tx` that pay our addresses (while unconfirmed, so
/// no height). `INSERT OR IGNORE`: an existing row keeps its (further-along)
/// state; explicit transitions happen in `on_mined` / `on_tip`.
fn upsert_incoming_utxos(
    conn: &Connection,
    params: &Params,
    tx: &RawTx,
    status: TxStatus,
    txid: &Txid,
) -> Result<(), LedgerError> {
    let is_coinbase = if tx.tx_type == TX_TYPE_COINBASE { 1 } else { 0 };
    // P7-S8-7 (item 2): a newly inserted coin row grows the watch set.
    let mut added = false;
    for (vout, out) in tx.outputs.iter().enumerate() {
        let Some(addr) = output_address(&out.script, params) else {
            continue;
        };
        let (base_flags, transfer) = output_flags(tx, vout, out);
        let flags = freeze_dust_on_incoming(conn, tx, base_flags, is_coinbase == 1, out.value)?;
        let known: bool = conn.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
            params![addr],
            |r| r.get(0),
        )?;
        if known {
            // `OR IGNORE`: an ignored (existing) row changes nothing, so
            // a zero means no new coin for this output.
            let n = conn.execute_cached(
                "INSERT OR IGNORE INTO utxos (txid, vout, address, amount_sat, height, status, flags, is_coinbase, asset_id, asset_amount, asset_unique_id)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    txid.as_bytes().to_vec(),
                    vout as i64,
                    addr,
                    out.value as i64,
                    status.db(),
                    flags as i64,
                    is_coinbase,
                    transfer.as_ref().map(|t| t.asset_id.clone()),
                    transfer.as_ref().map(|t| t.amount),
                    transfer.as_ref().and_then(|t| t.unique_id.map(|u| u as i64)),
                ],
            )?;
            added = added || n > 0;
        }
    }
    if added {
        bump_utxo_change_counter(conn)?;
    }
    Ok(())
}

/// Record the outputs of a mined tx as Confirmed at `height`; an existing
/// unconfirmed row (incl. Instant) moves forward, a row already
/// Confirmed/Final is left alone (no demotion).
fn upsert_mined_utxos(
    conn: &Connection,
    params: &Params,
    tx: &RawTx,
    height: u64,
    txid: &Txid,
) -> Result<(), LedgerError> {
    let is_coinbase = if tx.tx_type == TX_TYPE_COINBASE { 1 } else { 0 };
    // P7-S8-7 (item 2): a new coin row grows the watch set; an update of
    // an existing row (its Unverified/Pending/Instant row promoted to
    // Confirmed) is conservative — the coin was already watched and a
    // redundant rebuild costs one cheap index read.
    let mut touched = false;
    for (vout, out) in tx.outputs.iter().enumerate() {
        let Some(addr) = output_address(&out.script, params) else {
            continue;
        };
        let (base_flags, transfer) = output_flags(tx, vout, out);
        let flags = freeze_dust_on_incoming(conn, tx, base_flags, is_coinbase == 1, out.value)?;
        let known: bool = conn.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
            params![addr],
            |r| r.get(0),
        )?;
        if known {
            let n = conn.execute_cached(
                "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags, is_coinbase, asset_id, asset_amount, asset_unique_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'Confirmed', ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(txid, vout) DO UPDATE SET status = 'Confirmed', height = excluded.height
                 WHERE utxos.status IN ('Unverified', 'Pending', 'Instant')",
                params![
                    txid.as_bytes().to_vec(),
                    vout as i64,
                    addr,
                    out.value as i64,
                    height as i64,
                    flags as i64,
                    is_coinbase,
                    transfer.as_ref().map(|t| t.asset_id.clone()),
                    transfer.as_ref().map(|t| t.amount),
                    transfer.as_ref().and_then(|t| t.unique_id.map(|u| u as i64)),
                ],
            )?;
            touched = touched || n > 0;
        }
    }
    if touched {
        bump_utxo_change_counter(conn)?;
    }
    Ok(())
}

fn sync_utxo_status(
    conn: &Connection,
    txid: &Txid,
    from: TxStatus,
    to: TxStatus,
) -> Result<(), LedgerError> {
    conn.execute_cached(
        "UPDATE utxos SET status = ?2 WHERE txid = ?1 AND status = ?3",
        params![txid.as_bytes().to_vec(), to.db(), from.db()],
    )?;
    Ok(())
}

/// A pure status flip of the tx row — the lock/conflict/drop events change
/// nothing but the state (no height, no amounts).
fn set_tx_status(conn: &Connection, txid: &Txid, status: TxStatus) -> Result<(), LedgerError> {
    conn.execute_cached(
        "UPDATE transactions SET status = ?2 WHERE txid = ?1",
        params![txid.as_bytes().to_vec(), status.db()],
    )?;
    Ok(())
}

/// Record that a verified InstantSend lock for `txid` was processed
/// (`transactions.instant_locked = 1`, P6-BADGE-1). The flag is a fact:
/// it never drives a status transition, and it survives Confirmed, Final
/// and a restart — history reads it back through `TxSummary`.
fn set_instant_locked(conn: &Connection, txid: &Txid) -> Result<(), LedgerError> {
    conn.execute_cached(
        "UPDATE transactions SET instant_locked = 1 WHERE txid = ?1",
        params![txid.as_bytes().to_vec()],
    )?;
    Ok(())
}

/// Recompute the [`FLAG_IMMATURE`] bit on every mined coinbase coin against
/// `tip`: fewer than [`COINBASE_SPENDABLE_CONFIRMATIONS`] confirmations →
/// bit set ([`coinbase_spendable`]). Called
/// from `on_mined`, `on_tip` and `on_reorg`, so the stored flags follow the
/// persisted chain context under ONE rule. They are not recomputed at open:
/// a wallet written under an older rule (100 confirmations before P6-X36)
/// can hold a stale clear bit until the first of those events, which is
/// why [`Ledger::selectable_utxos`] sets the bit on its view from the live
/// rule and the balances use [`is_mature`].
/// A flagged row: txid, vout, height, flags, is_coinbase.
type FlaggedRow = (Vec<u8>, i64, Option<i64>, i64, i64);

fn refresh_coinbase_flags(conn: &Connection, tip: Option<u64>) -> Result<(), LedgerError> {
    // P6-V41c (finding 069 item 6): read only the rows the rule can change
    // instead of every mined coinbase row. A row outside both reads is a
    // mature coinbase coin with its Immature flag already clear, so the
    // rule below leaves it as it is. `young`: the coinbase rows the rule
    // calls immature (height above `tip - 100`, i.e. fewer than
    // `COINBASE_SPENDABLE_CONFIRMATIONS` = 101 confirmations; every row
    // before the first tip; a negative height as the rule's `as u64` reads
    // it), served by `idx_utxos_coinbase_height`. `flagged`: the rows whose
    // flag is set, served by `idx_utxos_immature`; the non-coinbase and
    // unmined ones are filtered here, exactly as the old full read's
    // `WHERE` did.
    let floor = match tip {
        Some(t) => {
            i64::try_from(t).unwrap_or(i64::MAX) - (COINBASE_SPENDABLE_CONFIRMATIONS as i64 - 1)
        }
        None => i64::MIN,
    };
    let mut rows: Vec<(Vec<u8>, i64, i64, i64)> = conn
        .prepare_cached(COINBASE_YOUNG_SQL)?
        .query_map(params![floor], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let flagged: Vec<FlaggedRow> = conn
        .prepare_cached(COINBASE_FLAGGED_SQL)?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.extend(
        flagged
            .into_iter()
            .filter_map(|(txid, vout, height, flags, coinbase)| {
                Some((txid, vout, height.filter(|_| coinbase == 1)?, flags))
            }),
    );
    // A row in both reads is young and flagged: the rule keeps it as is.
    for (txid, vout, height, flags) in rows {
        let mature = match tip {
            Some(t) => coinbase_spendable(height as u64, t),
            None => false,
        };
        let new_flags = (flags as u32 & !FLAG_IMMATURE) | u32::from(!mature);
        if new_flags != flags as u32 {
            conn.prepare_cached("UPDATE utxos SET flags = ?1 WHERE txid = ?2 AND vout = ?3")?
                .execute(params![new_flags as i64, txid, vout])?;
        }
    }
    Ok(())
}

/// [`refresh_coinbase_flags`]' young rows: the coinbase coins above the
/// maturity floor (or with a negative height), `idx_utxos_coinbase_height`.
/// Two searches of the index, not one `OR` (P6-X150: SQLite walks the whole
/// index for the `OR`, every coinbase coin of the wallet once per payment
/// booked). The second search leaves out what the first one returned.
const COINBASE_YOUNG_SQL: &str = "SELECT txid, vout, height, flags FROM utxos \
     WHERE is_coinbase = 1 AND height > ?1 \
     UNION ALL SELECT txid, vout, height, flags FROM utxos \
     WHERE is_coinbase = 1 AND height < 0 AND height <= ?1";
/// The watch set's not-yet-`Final` txids ([`Ledger::unfinal_txids_on`]),
/// served by the v10 partial index `idx_transactions_unfinal`.
const UNFINAL_SQL: &str = "SELECT txid FROM transactions WHERE status != 'Final'";
/// [`Ledger::watched_outpoints_on`]'s unspent coins, served by v11's
/// `idx_utxos_unspent` alone.
const WATCHED_UNSPENT_SQL: &str = "SELECT txid, vout FROM utxos WHERE spent_by_txid IS NULL";
/// [`Ledger::watched_outpoints_on`]'s spent coins: the not-yet-`Final` txs
/// (v10's `idx_transactions_unfinal`), then each one's coins by v11's
/// `idx_utxos_spent_by` (`CROSS JOIN` keeps that order). Both indexes are
/// read alone.
const WATCHED_SPENT_SQL: &str = "SELECT u.txid, u.vout FROM transactions t \
     CROSS JOIN utxos u ON u.spent_by_txid = t.txid AND u.spent_by_txid IS NOT NULL \
     WHERE t.status != 'Final'";
/// The Final rule's per-tip read of the `Confirmed` rows (`on_tip`),
/// served by the v5 partial index `idx_transactions_confirmed`.
const TIP_CONFIRMED_SQL: &str = "SELECT txid, height FROM transactions WHERE status = 'Confirmed'";
/// [`refresh_coinbase_flags`]' flagged rows (`idx_utxos_immature`).
const COINBASE_FLAGGED_SQL: &str =
    "SELECT txid, vout, height, flags, is_coinbase FROM utxos WHERE (flags & 1) != 0";

fn save_chain(conn: &Connection, c: &ChainContext) -> Result<(), LedgerError> {
    let tip = c.tip_height.map(|h| h.to_string()).unwrap_or_default();
    for (key, value) in [
        ("ledger.tip_height", tip),
        (
            "ledger.pow_verified_through",
            c.pow_verified_through.to_string(),
        ),
        (
            "ledger.chainlocked_height",
            c.chainlocked_height
                .map(|h| h.to_string())
                .unwrap_or_default(),
        ),
    ] {
        conn.execute_cached(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
    }
    Ok(())
}

fn load_chain(db: &WalletDb) -> Result<ChainContext, LedgerError> {
    let conn = db.conn();
    let get = |key: &str| -> Result<String, LedgerError> {
        Ok(conn
            .query_row_cached(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default())
    };
    let parse = |s: String| -> Result<Option<u64>, LedgerError> {
        if s.is_empty() {
            return Ok(None);
        }
        s.parse::<u64>()
            .ok()
            .map(Some)
            .ok_or_else(|| LedgerError::Corrupt(format!("chain setting {s:?}")))
    };
    let mut c = ChainContext::empty();
    c.tip_height = parse(get("ledger.tip_height")?)?;
    c.pow_verified_through = parse(get("ledger.pow_verified_through")?)?.unwrap_or(0);
    c.chainlocked_height = parse(get("ledger.chainlocked_height")?)?;
    Ok(c)
}

// ---------------------------------------------------------------------------
// P4F-16 — generated-ledger oracle test (Fable 033)

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::tx::{OutPoint, TxIn};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const ASSET: &str = "aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff0011";
    /// Header-time bands (Unix seconds): receives 100-199, spends/assets
    /// 200-299, futures 300-399 — every height in a band shares one time,
    /// so rows tie on `time` (the `txid DESC` tiebreak gets exercised).
    const T0: i64 = 1_500_000;
    const T1: i64 = 1_550_000;
    const T2: i64 = 1_600_000;

    /// Deterministic xorshift — the generated ledger is reproducible.
    struct Lcg(u64);
    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn hash(&mut self) -> [u8; 20] {
            let mut h = [0u8; 20];
            for b in h.iter_mut() {
                *b = self.below(256) as u8;
            }
            if h == [0u8; 20] {
                h[0] = 0xAB;
            }
            h
        }
    }

    pub(super) fn p2pkh_script(h: [u8; 20]) -> Vec<u8> {
        let mut s = vec![0x76u8, 0xa9, 0x14];
        s.extend_from_slice(&h);
        s.push(0x88);
        s.push(0xac);
        s
    }

    pub(super) fn addr_string(h: [u8; 20], params: &Params) -> String {
        output_address(&p2pkh_script(h), params).expect("P2PKH decodes")
    }

    pub(super) fn asset_out(to: [u8; 20], amount: i64) -> Vec<u8> {
        let transfer = AssetTransfer {
            asset_id: ASSET.into(),
            is_unique: false,
            unique_id: None,
            amount,
        };
        Script::p2pkh_asset_transfer(Hash160::from_stored(to), &transfer)
            .expect("asset script builds")
            .as_bytes()
            .to_vec()
    }

    pub(super) fn plain_tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
        RawTx {
            version: 1,
            tx_type: 0,
            inputs,
            outputs,
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    pub(super) fn zero_input(vout: u32) -> TxIn {
        TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }
    }

    /// A type-7 future tx paying `outputs`; `maturity`/`lock_time` of `-1`
    /// disable that trigger (spec 05 §3.5).
    pub(super) fn future_tx(outputs: Vec<TxOut>, maturity: i32, lock_time: i32) -> RawTx {
        let payload = FutureTx {
            version: 1,
            maturity,
            lock_time,
            lock_output_index: 0,
            fee: 0,
            updatable_by_destination: false,
            ex_chain_type: 0,
            external_payout_script: vec![],
            external_txid: Txid::ZERO,
            external_confirmations: 0,
            inputs_hash: Hash256::ZERO,
        };
        let mut enc = Encoder::new();
        payload.encode(&mut enc).expect("encode FutureTx");
        RawTx {
            version: 3,
            tx_type: 7,
            inputs: vec![zero_input(0)],
            outputs,
            nlocktime: 0,
            extra_payload: enc.finish(),
        }
    }

    /// A fresh ledger in a temp dir.
    pub(super) fn temp_ledger(tag: &str) -> (PathBuf, Ledger) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rl-ledger-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.sqlite");
        let ledger = Ledger::create(&path, Params::REGTEST).expect("create ledger");
        (path, ledger)
    }

    /// Build a deterministic ledger of `n` transactions mixing every
    /// category the card names — receives, spends (multi-input, own change
    /// to a chain-1 address, some with an asset leg), futures (all four
    /// trigger combinations), pure asset receipts, asset sends, and
    /// unconfirmed receives (Pending + Unverified) — plus `address_book`
    /// labels and equal header times per height band.
    pub(super) fn generate(ledger: &mut Ledger, n: usize) {
        let params = ledger.params();
        let mut rng = Lcg::new(0x5EED_C0DE);
        let addrs: Vec<[u8; 20]> = (0..40).map(|_| rng.hash()).collect();
        let chg = rng.hash();
        {
            let conn = ledger.db().conn();
            // All receive addresses are ours (chain 0), else receives
            // would not be relevant; the change address is chain 1
            // (PLAN §6.5).
            for (i, h) in addrs.iter().enumerate() {
                conn.execute(
                    "INSERT INTO addresses (account, chain, derivation_index, address) \
                     VALUES (0, 0, ?1, ?2)",
                    params![i as i64, addr_string(*h, &params)],
                )
                .expect("address row");
            }
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 1, 0, ?1)",
                params![addr_string(chg, &params)],
            )
            .expect("change address row");
            // Labels for a third of the receive addresses (history label filter).
            for (i, h) in addrs.iter().take(13).enumerate() {
                conn.execute(
                    "INSERT OR REPLACE INTO address_book (address, label) VALUES (?1, ?2)",
                    params![addr_string(*h, &params), format!("L{i}")],
                )
                .expect("label row");
            }
        }
        // Equal header times across each band, recorded before any tx lands
        // there (this save's `keep` set holds them).
        let mut rows: Vec<(u64, i64)> = Vec::new();
        for h in 100u64..200 {
            rows.push((h, T0));
        }
        for h in 200u64..300 {
            rows.push((h, T1));
        }
        for h in 300u64..400 {
            rows.push((h, T2));
        }
        ledger.note_header_times(&rows).expect("note header times");

        let stranger = |i: u64| {
            let mut s = [0u8; 20];
            s[0] = 0xF0;
            s[1] = (i >> 24) as u8;
            s[2] = (i >> 16) as u8;
            s[3] = (i >> 8) as u8;
            s[4] = i as u8;
            s
        };
        let mine = |ledger: &mut Ledger, tx: &RawTx, height: u64| {
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: tx.clone(),
                    height,
                    block_hash: Hash256::of(b"band"),
                })
                .expect("apply Mined");
        };
        let mut pool: Vec<(Txid, u32)> = Vec::new();
        for i in 0..n {
            let i64 = i as u64;
            match i % 20 {
                // Mined receive to a (mostly) labelled address, band 100-199.
                0 | 1 | 2 | 3 | 18 | 19 => {
                    let amount = 10_000 + (i64 % 1_000_000) * 7;
                    let tx = plain_tx(
                        vec![zero_input(0)],
                        vec![TxOut {
                            value: amount,
                            script: p2pkh_script(addrs[i % 40]),
                        }],
                    );
                    mine(ledger, &tx, 100 + (i64 % 100));
                    pool.push((tx.txid(), 0));
                }
                // Spend: 1-3 pool coins → half to a stranger, RTM change to
                // the chain-1 address; every 5th also pays ASSET. Statuses
                // mix unverified / pending / own-broadcast / mined.
                4..=8 => {
                    if pool.is_empty() {
                        let tx = plain_tx(
                            vec![zero_input(0)],
                            vec![TxOut {
                                value: 10_000,
                                script: p2pkh_script(addrs[i % 40]),
                            }],
                        );
                        mine(ledger, &tx, 100 + (i64 % 100));
                        pool.push((tx.txid(), 0));
                    } else {
                        let k = (1 + rng.below(3) as usize).min(pool.len());
                        let consumed: Vec<(Txid, u32)> = pool.drain(pool.len() - k..).collect();
                        let total: u64 = consumed
                            .iter()
                            .map(|(t, v)| {
                                ledger
                                    .db()
                                    .conn()
                                    .query_row(
                                        "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                                        params![t.as_bytes().to_vec(), *v as i64],
                                        |r| r.get::<_, i64>(0),
                                    )
                                    .expect("consumed coin tracked") as u64
                            })
                            .sum();
                        let pay = total / 2;
                        let change = total - pay - 1_000;
                        let mut outputs = vec![TxOut {
                            value: pay,
                            script: p2pkh_script(stranger(i64)),
                        }];
                        if i % 5 == 0 {
                            outputs.push(TxOut {
                                value: 0,
                                script: asset_out(stranger(i64), 3),
                            });
                        }
                        outputs.push(TxOut {
                            value: change,
                            script: p2pkh_script(chg),
                        });
                        let tx = plain_tx(
                            consumed
                                .into_iter()
                                .map(|(t, v)| TxIn {
                                    prev_out: OutPoint { txid: t, vout: v },
                                    script_sig: vec![],
                                    sequence: 0xFFFFFFFF,
                                })
                                .collect(),
                            outputs,
                        );
                        match i % 7 {
                            3 => ledger
                                .apply(&LedgerEvent::SeenUnconfirmed {
                                    tx: tx.clone(),
                                    peers: 1,
                                })
                                .expect("unverified spend"),
                            5 => ledger
                                .apply(&LedgerEvent::SeenUnconfirmed {
                                    tx: tx.clone(),
                                    peers: 2,
                                })
                                .expect("pending foreign spend"),
                            _ => {
                                if i % 5 == 2 {
                                    ledger
                                        .apply(&LedgerEvent::OwnBroadcast { tx })
                                        .expect("own broadcast");
                                } else {
                                    mine(ledger, &tx, 200 + (i64 % 100));
                                }
                            }
                        }
                    }
                }
                // Futures, all four trigger combinations (tip ends at 1000):
                // block-matured, block-locked, time-matured, never.
                9..=12 => {
                    let (maturity, lock_time, h) = match i % 8 {
                        0 | 1 => (1, -1, 300 + i64 % 100),
                        2 | 3 => (10_000, -1, 300 + i64 % 100),
                        4 | 5 => (-1, 40_000, 200 + i64 % 100),
                        _ => (-1, -1, 300 + i64 % 100),
                    };
                    let tx = future_tx(
                        vec![TxOut {
                            value: 5_000 + (i64 % 1_000_000) * 7,
                            script: p2pkh_script(addrs[i % 40]),
                        }],
                        maturity,
                        lock_time,
                    );
                    mine(ledger, &tx, h);
                }
                // Pure asset receipt (0 RTM, no RTM legs).
                13 => {
                    let tx = plain_tx(
                        vec![zero_input(1)],
                        vec![TxOut {
                            value: 0,
                            script: asset_out(addrs[i % 40], 5 + (i64 % 97) as i64),
                        }],
                    );
                    mine(ledger, &tx, 200 + (i64 % 100));
                }
                // Unconfirmed receive: Pending (2 peers) / Unverified (1).
                14..=16 => {
                    let peers = if i % 3 == 0 { 2 } else { 1 };
                    let tx = plain_tx(
                        vec![zero_input(2)],
                        vec![TxOut {
                            value: 4_000 + (i64 % 1_000_000) * 3,
                            script: p2pkh_script(addrs[i % 40]),
                        }],
                    );
                    ledger
                        .apply(&LedgerEvent::SeenUnconfirmed { tx, peers })
                        .expect("unconfirmed receive");
                }
                // Asset send: consumes a pool coin, pays ASSET + RTM change
                // (its base-RTM row is the fee).
                17 => {
                    if let Some((t, v)) = pool.pop() {
                        let amt: i64 = ledger
                            .db()
                            .conn()
                            .query_row(
                                "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                                params![t.as_bytes().to_vec(), v as i64],
                                |r| r.get(0),
                            )
                            .expect("asset-send coin tracked");
                        let tx = plain_tx(
                            vec![TxIn {
                                prev_out: OutPoint { txid: t, vout: v },
                                script_sig: vec![],
                                sequence: 0xFFFFFFFF,
                            }],
                            vec![
                                TxOut {
                                    value: 0,
                                    script: asset_out(stranger(i64), 3),
                                },
                                TxOut {
                                    value: amt as u64 - 1_000,
                                    script: p2pkh_script(chg),
                                },
                            ],
                        );
                        mine(ledger, &tx, 200 + (i64 % 100));
                    } else {
                        // Pool exhausted (tiny ledgers): a plain receive.
                        let tx = plain_tx(
                            vec![zero_input(0)],
                            vec![TxOut {
                                value: 10_000,
                                script: p2pkh_script(addrs[i % 40]),
                            }],
                        );
                        mine(ledger, &tx, 100 + (i64 % 100));
                        pool.push((tx.txid(), 0));
                    }
                }
                _ => unreachable!("i % 20 covers 0..20"),
            }
        }
        // Tip far past everything: the PoW-final rule re-runs and the
        // block trigger matures the maturity-1 futures.
        ledger
            .apply(&LedgerEvent::Tip {
                height: 1000,
                pow_verified_through: 1000,
                chainlocked_height: None,
            })
            .expect("advance tip");
    }

    /// [`Ledger::balances`] (batched, Fable 033) must match the per-row
    /// [`Ledger::balances_oracle`] byte for byte on a 2,000-row generated
    /// ledger — receives, spends, futures, assets, labels and equal
    /// timestamps all in play.
    /// P6-V04-F1 (finding 012 item 4): a read-only ledger beside the open
    /// writer reads the same balances and refuses to apply an event.
    #[test]
    fn read_only_ledger_reads_beside_the_writer_and_applies_nothing() {
        let (path, mut ledger) = temp_ledger("ro");
        generate(&mut ledger, 50);
        let ro = Ledger::open_read_only(&path, Params::REGTEST).expect("read-only open");
        assert_eq!(
            ro.balances().expect("ro balances"),
            ledger.balances().expect("rw balances")
        );
        assert!(ro.db().is_read_only());
        let next = ro.chain().tip_height.unwrap_or(0) + 1_000;
        let mut ro = ro;
        assert!(
            ro.apply(&LedgerEvent::Tip {
                height: next,
                pow_verified_through: next,
                chainlocked_height: None,
            })
            .is_err(),
            "a read-only ledger applies nothing"
        );
        drop(ro);
        drop(ledger);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn balances_matches_oracle_on_2000_row_ledger() {
        let (dir, mut ledger) = temp_ledger("oracle");
        generate(&mut ledger, 2000);
        let fast = ledger.balances().expect("balances");
        let old = ledger.balances_oracle().expect("balances oracle");
        assert_eq!(fast, old, "fast balances diverged from the per-row oracle");
        // Every bucket is non-empty — the generator exercises each path.
        assert!(fast.available > 0, "available: {fast:?}");
        assert!(fast.pending > 0, "pending: {fast:?}");
        assert!(fast.locked > 0, "locked: {fast:?}");
        drop(ledger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Timing evidence for the P4F-16 commit body (run release, ignored):
    /// `cargo test -p rl-wallet --release balances_timing_5000 -- --ignored`.
    #[test]
    #[ignore = "manual timing evidence for the P4F-16 commit body"]
    fn balances_timing_5000() {
        let (dir, mut ledger) = temp_ledger("timing");
        generate(&mut ledger, 5000);
        let best = |f: &dyn Fn() -> Result<Balances, LedgerError>| {
            let mut t = Duration::MAX;
            for _ in 0..3 {
                let s = Instant::now();
                f().unwrap();
                t = t.min(s.elapsed());
            }
            t
        };
        let fast = best(&|| ledger.balances());
        let old = best(&|| ledger.balances_oracle());
        eprintln!(
            "balances on a 5,000-row ledger (release): fast {fast:?} vs per-row oracle {old:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// [`Ledger::confirmed_txids`] lists exactly the `Confirmed` rows (the
    /// Tip-flip set) in txid order, excludes every other status, and reads
    /// empty once a covering tip flips the rows to `Final` (P6-A2f).
    #[test]
    fn confirmed_txids_lists_only_confirmed_rows_in_txid_order() {
        let (dir, mut ledger) = temp_ledger("confirmed");
        let params = ledger.params();
        let h = [0x2Au8; 20];
        {
            let conn = ledger.db().conn();
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                params![addr_string(h, &params)],
            )
            .expect("address row");
        }
        // Three distinct receives (the amount keeps the txids apart).
        let receive = |amount: u64| {
            plain_tx(
                vec![zero_input(0)],
                vec![TxOut {
                    value: amount,
                    script: p2pkh_script(h),
                }],
            )
        };
        let tx_a = receive(1_000);
        let tx_b = receive(2_000);
        let tx_c = receive(3_000);
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx_a.clone(),
                height: 100,
                block_hash: Hash256::of(b"a"),
            })
            .expect("mine a");
        ledger
            .apply(&LedgerEvent::SeenUnconfirmed {
                tx: tx_b.clone(),
                peers: 2,
            })
            .expect("see b");
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx_c.clone(),
                height: 101,
                block_hash: Hash256::of(b"c"),
            })
            .expect("mine c");

        let a = tx_a.txid();
        let b = tx_b.txid();
        let c = tx_c.txid();
        let got = ledger.confirmed_txids().expect("confirmed");
        assert_eq!(got.len(), 2, "the Pending row must not be listed: {got:?}");
        assert!(!got.contains(&b), "{got:?}");
        // txid-byte order (the SQL `ORDER BY txid`), not insertion order.
        let mut want = vec![a, c];
        want.sort_by(|x, y| x.as_bytes().cmp(y.as_bytes()));
        assert_eq!(got, want, "ORDER BY txid");

        // A covering tip flips both to Final — the set empties.
        ledger
            .apply(&LedgerEvent::Tip {
                height: 200,
                pow_verified_through: 200,
                chainlocked_height: None,
            })
            .expect("tip");
        let after = ledger.confirmed_txids().expect("confirmed after tip");
        assert!(after.is_empty(), "flipped rows read Final: {after:?}");
        drop(ledger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V41a (finding 057 item 3): `apply` nests inside a caller's open
    /// transaction (the sync driver's one transaction per scan batch, which
    /// also writes the resume marker): the event commits with the caller's
    /// COMMIT and vanishes with its ROLLBACK, and a failed event rolls back
    /// only its own changes while the caller's transaction stays open.
    /// Pre-V41a `apply` issued `BEGIN`, which SQLite refuses inside a
    /// transaction.
    #[test]
    fn apply_nests_inside_a_callers_transaction() {
        let (path, mut ledger) = temp_ledger("nest");
        let params = ledger.params();
        let h = [0x3Cu8; 20];
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                params![addr_string(h, &params)],
            )
            .expect("address row");
        let pay = |value| TxOut {
            value,
            script: p2pkh_script(h),
        };
        let t1 = plain_tx(vec![zero_input(1)], vec![pay(1_000)]);
        let t2 = plain_tx(vec![zero_input(2)], vec![pay(2_000)]);
        let t3 = plain_tx(vec![zero_input(3)], vec![pay(3_000)]);
        let mined = |tx: &RawTx| LedgerEvent::Mined {
            tx: tx.clone(),
            height: 100,
            block_hash: Hash256::of(b"nest"),
        };
        let rows = |l: &Ledger| -> i64 {
            l.db()
                .conn()
                .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
                .expect("count")
        };

        // Rolled back with the caller.
        ledger.db().conn().execute_batch("BEGIN").expect("begin");
        ledger
            .apply(&mined(&t1))
            .expect("apply nests in the caller's transaction");
        assert!(
            !ledger.db().conn().is_autocommit(),
            "the caller's transaction stays open"
        );
        ledger
            .db()
            .conn()
            .execute_batch("ROLLBACK")
            .expect("rollback");
        assert_eq!(rows(&ledger), 0, "the event rolled back with the caller");

        // A failing event inside: only its own changes go, the rest commits
        // with the caller.
        let hex: String = t3
            .txid()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        ledger
            .db()
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER boom BEFORE INSERT ON transactions WHEN NEW.txid = X'{hex}' \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ))
            .expect("trigger");
        ledger.db().conn().execute_batch("BEGIN").expect("begin");
        ledger.apply(&mined(&t2)).expect("the good event");
        assert!(
            ledger.apply(&mined(&t3)).is_err(),
            "the injected failure surfaces"
        );
        assert!(
            !ledger.db().conn().is_autocommit(),
            "a failed event leaves the caller's transaction open"
        );
        ledger.db().conn().execute_batch("COMMIT").expect("commit");
        assert_eq!(
            rows(&ledger),
            1,
            "the good event committed with the caller; the failed one left nothing"
        );
        drop(ledger);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// P6-X150: header times held for a batch's transaction end up exactly
    /// as the event-by-event writes leave them, and the memory never outlives
    /// the transaction it was read in.
    #[test]
    fn x150_held_header_times_equal_the_single_writes() {
        let h = [0x5Du8; 20];
        let setup = |tag: &str| {
            let (path, ledger) = temp_ledger(tag);
            let addr = addr_string(h, &ledger.params());
            ledger
                .db()
                .conn()
                .execute(
                    "INSERT INTO addresses (account, chain, derivation_index, address) \
                     VALUES (0, 0, 0, ?1)",
                    params![addr],
                )
                .expect("address row");
            (path, ledger)
        };
        let pay = |seed: u8, height: u64| {
            let out = TxOut {
                value: 1_000 + u64::from(seed),
                script: p2pkh_script(h),
            };
            LedgerEvent::Mined {
                tx: plain_tx(vec![zero_input(u32::from(seed))], vec![out]),
                height,
                block_hash: Hash256::of(&[seed]),
            }
        };
        let stored = |l: &Ledger| -> Option<String> {
            l.db()
                .conn()
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![HEADER_TIMES_KEY],
                    |r| r.get(0),
                )
                .optional()
                .expect("settings read")
        };
        let tx_times = |l: &Ledger| -> Vec<i64> {
            let mut q = l
                .db()
                .conn()
                .prepare("SELECT time FROM transactions ORDER BY height, txid")
                .expect("prepare");
            q.query_map([], |r| r.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        let sql = |l: &Ledger, s: &str| l.db().conn().execute_batch(s).expect("sql");
        // Both start with the tip's time (the newest entry, no tx in it) and
        // one booked payment.
        let events: Vec<(u64, u8)> = vec![(100, 1), (101, 2), (101, 3), (140, 4), (90, 5)];
        let time = |height: u64| 1_500_000 + height as i64;
        let (path_a, mut a) = setup("x150-single");
        let (path_b, mut b) = setup("x150-held");
        for l in [&mut a, &mut b] {
            l.note_header_times(&[(500, time(500))]).expect("tip");
            l.note_header_times(&[(80, time(80))]).expect("first");
            l.apply(&pay(9, 80)).expect("first books");
        }
        for (height, seed) in &events {
            a.note_header_times(&[(*height, time(*height))])
                .expect("note");
            a.apply(&pay(*seed, *height)).expect("books");
        }
        let before = change_counter(b.db().conn()).expect("counter");
        sql(&b, "BEGIN IMMEDIATE");
        b.hold_header_times();
        let rows: Vec<(u64, i64)> = events.iter().map(|(h, _)| (*h, time(*h))).collect();
        b.note_header_times(&rows).expect("one write");
        for (height, seed) in &events {
            b.note_header_times(&[(*height, time(*height))])
                .expect("nothing new");
            b.apply(&pay(*seed, *height)).expect("books");
        }
        assert_eq!(b.times.as_ref().map(BTreeMap::len), Some(6), "held");
        sql(&b, "COMMIT");
        b.release_header_times();
        assert!(b.times.is_none(), "released");
        assert_eq!(
            change_counter(b.db().conn()).expect("counter") - before,
            1 + events.len() as u64,
            "one write of the times for the whole batch"
        );
        assert_eq!(stored(&a), stored(&b));
        assert_eq!(
            stored(&b).expect("stored").split(',').count(),
            6,
            "80, 90, 100, 101, 140 and the tip's"
        );
        assert_eq!(tx_times(&a), tx_times(&b));
        assert_eq!(
            tx_times(&b)[1],
            time(90),
            "each tx has its own block's time"
        );
        assert_eq!(a.balances().expect("a"), b.balances().expect("b"));

        // Rolled back: the held map goes with the transaction.
        let keep = stored(&b);
        sql(&b, "BEGIN IMMEDIATE");
        b.hold_header_times();
        b.note_header_times(&[(150, 7), (500, 8)])
            .expect("in the transaction");
        sql(&b, "ROLLBACK");
        // Even before the owner says so, a read outside the transaction
        // takes the stored row (a statement can roll a batch back by itself).
        b.apply(&pay(6, 150)).expect("books");
        assert_ne!(tx_times(&b)[5], 7, "150's time was rolled back");
        b.release_header_times();
        assert_eq!(stored(&b), keep, "the stored times are untouched");
        b.note_header_times(&[(150, 9)]).expect("again");
        assert!(stored(&b).expect("stored").contains("150:9"));

        // A reorg inside the transaction rewrites the row; the memory follows.
        sql(&b, "BEGIN IMMEDIATE");
        b.hold_header_times();
        b.note_header_times(&[(160, 11)]).expect("held");
        b.apply(&LedgerEvent::Reorg { fork_height: 120 })
            .expect("reorg");
        assert!(b.times.is_none(), "dropped with the reorg");
        b.note_header_times(&[(121, 12)]).expect("after the reorg");
        sql(&b, "COMMIT");
        b.release_header_times();
        let left = stored(&b).expect("stored");
        assert!(left.contains("121:12"), "{left}");
        for gone in ["140:", "150:", "160:", "500:"] {
            assert!(!left.contains(gone), "{gone} in {left}");
        }
        drop((a, b));
        for path in [path_a, path_b] {
            let _ = std::fs::remove_dir_all(path.parent().expect("parent dir"));
        }
    }

    /// The persisted change counter (P6-A2f): `0` on a fresh ledger, bumped
    /// by every committed mutation, untouched by a rolled-back one, and
    /// surviving a reopen (every CLI call is a fresh process).
    #[test]
    fn change_counter_bumps_on_committed_mutations_and_persists() {
        let (path, mut ledger) = temp_ledger("counter");
        let params = ledger.params();
        let h = [0x2Bu8; 20];
        {
            let conn = ledger.db().conn();
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                params![addr_string(h, &params)],
            )
            .expect("address row");
        }
        let counter = |l: &Ledger| change_counter(l.db().conn()).expect("counter");
        assert_eq!(
            counter(&ledger),
            0,
            "a fresh ledger has no settings row yet"
        );

        let tx = plain_tx(
            vec![zero_input(0)],
            vec![TxOut {
                value: 1_000,
                script: p2pkh_script(h),
            }],
        );
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx.clone(),
                height: 100,
                block_hash: Hash256::of(b"t"),
            })
            .expect("mine");
        assert_eq!(counter(&ledger), 1, "apply commits the bump");
        ledger
            .note_header_times(&[(100, 1_500_000)])
            .expect("times");
        assert_eq!(counter(&ledger), 2, "note_header_times bumps");

        let coin = tx.txid();
        ledger.freeze_coin(&coin, 0).expect("freeze");
        assert_eq!(counter(&ledger), 3, "freeze bumps");
        ledger.unfreeze_coin(&coin, 0).expect("unfreeze");
        assert_eq!(counter(&ledger), 4, "unfreeze bumps");

        // A failed mutation rolls back — the bump goes with it.
        let unknown = Txid::of(&[0xEEu8; 32]);
        assert!(ledger.freeze_coin(&unknown, 0).is_err(), "unknown coin");
        assert_eq!(counter(&ledger), 4, "a rolled-back mutation does not bump");

        // Persistence across a reopen.
        drop(ledger);
        let reopened = Ledger::open(&path, Params::REGTEST).expect("reopen");
        assert_eq!(
            change_counter(reopened.db().conn()).expect("counter"),
            4,
            "the counter persists across a reopen"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent dir"));
    }
}
