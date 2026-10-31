//! Ledger: the wallet's transaction and coin state machine (P3-B1-1, PLAN §6.3/§6.4).
//!
//! The [`Ledger`] is the single owner of wallet transaction state. It persists
//! to `wallet.sqlite` (the `rl-store` database) and is fed by a ledger-owned
//! [`LedgerEvent`] enum — rl-wallet never sees rl-spv types:
//!
//! - [`LedgerEvent::SeenUnconfirmed`] — a peer relayed an unconfirmed tx. A
//!   tx is `Unverified` until a second peer or our own broadcast confirms it
//!   (PLAN §6.3); from then on it is `Pending`.
//! - [`LedgerEvent::OwnBroadcast`] — we broadcast the tx ourselves; it counts
//!   as the second confirmation source immediately.
//! - [`LedgerEvent::Mined`] — the tx was seen in a block; it becomes
//!   `Confirmed(height)`.
//! - [`LedgerEvent::Tip`] — new chain tip with the PoW-verified frontier and
//!   ChainLock height. Drives the Final rule (below) and chain context, which
//!   is persisted so close/reopen keeps everything.
//!
//! **Final rule (PLAN §5.13):** a confirmed tx at height `h` is `Final` when
//! it has at least [`FINALITY_DEPTH`] (6) confirmations and every header
//! through the 6th confirmation is PoW-verified (`pow_verified_through ≥ h+5`),
//! or a ChainLock sits at or above `h`.
//!
//! **Balances (PLAN §6.4, this card's scope):**
//!
//! - Available = Confirmed + Final incoming, plus our own unconfirmed change
//!   (internal-chain outputs of txs that spend one of our coins);
//! - Pending = Unverified + Pending incoming (not our own change).
//!
//! Coinbase/smartnode rewards stay out of Available until 100 confirmations
//! (maturity, PLAN §5.13) — the Locked balance for them lands in P3-B1-2.
//! Instant and Locked arrive with P3-B1-2 as well.
//!
//! Reorg handling (conflict, re-mine, status rollback) is P3-B1-2; this module
//! only ever moves state forward within its own scope.

mod error;

pub use error::LedgerError;

use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{RawTx, Txid};
use rl_store::WalletDb;
use rusqlite::{Connection, OptionalExtension, params};

/// Confirmations required for the Final rule (PLAN §5.13, FINALITY_DEPTH).
pub const FINALITY_DEPTH: u64 = 6;

/// Coinbase/smartnode reward maturity in confirmations (PLAN §5.13).
pub const COINBASE_MATURITY: u64 = 100;

/// Tx type of a coinbase transaction (`TxType::Coinbase` on the wire).
const TX_TYPE_COINBASE: u16 = 5;

/// P2PKH: `OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG`.
const P2PKH_LEN: usize = 25;
/// P2SH: `OP_HASH160 <20> OP_EQUAL`.
const P2SH_LEN: usize = 23;

/// Transaction states (PLAN §6.3). The first five are reached in this card;
/// `Instant` is written by P3-B1-2 (InstantSend) and `Conflicted`/`Dropped`
/// by P3-B1-2's reorg handling.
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

    fn parse(s: &str) -> Option<Self> {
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
/// rl-spv translates its own event stream into these. P3-B1-2 adds the reorg
/// events.
#[derive(Clone, Debug)]
pub enum LedgerEvent {
    /// A peer relayed `tx` unconfirmed. `peers` is how many distinct peers
    /// have now relayed it (2+ promotes Unverified → Pending).
    SeenUnconfirmed { tx: RawTx, peers: u32 },
    /// We broadcast `tx` ourselves. Counts as a second confirmation source.
    OwnBroadcast { tx: RawTx },
    /// `tx` was mined in the block `block_hash` at `height`.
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

/// Balances (PLAN §6.4, P3-B1-1 scope). P3-B1-2 adds `instant` and `locked`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balances {
    /// Confirmed + Final incoming, plus our own unconfirmed change.
    pub available: u64,
    /// Unverified + Pending incoming that is not our own change.
    pub pending: u64,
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
    /// The coin came from a coinbase output (100-block maturity).
    pub is_coinbase: bool,
    /// Set once the spending tx is mined (who spent it).
    pub spent_by: Option<(Txid, u32)>,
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
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Map a P2PKH/P2SH output script to its address string, if decodable.
fn output_address(script: &[u8], params: &Params) -> Option<String> {
    let s = Script::new(script.to_vec());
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

fn decode_tx(raw: &[u8]) -> Result<RawTx, LedgerError> {
    RawTx::decode(&mut Decoder::new(raw)).map_err(|e| LedgerError::Decode(e.to_string()))
}

fn encode_tx(tx: &RawTx) -> Result<Vec<u8>, LedgerError> {
    let mut e = Encoder::new();
    tx.encode(&mut e)
        .map_err(|e| LedgerError::Decode(e.to_string()))?;
    Ok(e.finish())
}

/// Raw `utxos` columns as read by [`Ledger::balances`] (before the
/// `UtxoView` decode).
type BalanceRow = (Vec<u8>, i64, String, i64, String, Option<i64>, i64);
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
        })
    }

    /// Open an existing ledger, migrating forward if needed and restoring
    /// the persisted chain context.
    pub fn open(path: impl AsRef<std::path::Path>, params: Params) -> Result<Self, LedgerError> {
        let db = WalletDb::open(path)?;
        let chain = load_chain(&db)?;
        Ok(Self { db, params, chain })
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
    /// transaction (`BEGIN`/`COMMIT`), so a failure mid-event rolls back and
    /// leaves the ledger unchanged.
    pub fn apply(&mut self, ev: &LedgerEvent) -> Result<(), LedgerError> {
        let conn = self.db.conn();
        conn.execute("BEGIN", [])?;
        let outcome: Result<Option<ChainContext>, LedgerError> = match ev {
            LedgerEvent::SeenUnconfirmed { tx, peers } => {
                self.on_seen(tx, *peers, conn)?;
                Ok(None)
            }
            LedgerEvent::OwnBroadcast { tx } => {
                self.on_own_broadcast(tx, conn)?;
                Ok(None)
            }
            LedgerEvent::Mined {
                tx,
                height,
                block_hash,
            } => {
                self.on_mined(tx, *height, *block_hash, conn)?;
                Ok(None)
            }
            LedgerEvent::Tip {
                height,
                pow_verified_through,
                chainlocked_height,
            } => Ok(Some(self.on_tip(
                *height,
                *pow_verified_through,
                *chainlocked_height,
                conn,
            )?)),
        };
        match outcome {
            Ok(new_chain) => {
                conn.execute("COMMIT", [])?;
                if let Some(chain) = new_chain {
                    self.chain = chain;
                }
                Ok(())
            }
            Err(e) => {
                // Best-effort rollback; the typed error wins.
                let _ = conn.execute("ROLLBACK", []);
                Err(e)
            }
        }
    }

    /// Is this tx worth tracking? True when it pays one of our addresses or
    /// spends one of our outpoints (PLAN §6.3 "relevant").
    pub fn relevant(&self, tx: &RawTx) -> Result<bool, LedgerError> {
        relevant_on(self.db.conn(), &self.params, tx)
    }

    /// Current balances (PLAN §6.4, this card's scope).
    pub fn balances(&self) -> Result<Balances, LedgerError> {
        let conn = self.db.conn();
        let mut available = 0u64;
        let mut pending = 0u64;
        let mut stmt = conn.prepare(
            "SELECT txid, vout, address, amount_sat, status, height, is_coinbase FROM utxos WHERE spent_by_txid IS NULL",
        )?;
        let raw: Vec<BalanceRow> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (txid_bytes, vout, address, amount, status, height, coinbase) in raw {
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
            };
            if !is_mature(&row, self.chain.tip_height) {
                // Immature coinbase: out of Available (Locked in P3-B1-2).
                continue;
            }
            match row.status {
                TxStatus::Confirmed | TxStatus::Final => {
                    available = available.saturating_add(row.amount_sat);
                }
                TxStatus::Unverified | TxStatus::Pending => {
                    if self.is_own_change(&row, conn)? {
                        available = available.saturating_add(row.amount_sat);
                    } else {
                        pending = pending.saturating_add(row.amount_sat);
                    }
                }
                // Instant (B1-2), Conflicted/Dropped: not counted here.
                _ => {}
            }
        }
        Ok(Balances { available, pending })
    }

    /// The status of a tracked tx, if any.
    pub fn status_of(&self, txid: &Txid) -> Result<Option<TxStatus>, LedgerError> {
        let status: Option<String> = self
            .db
            .conn()
            .query_row(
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

    /// Confirmations of a mined tx: `tip - height + 1`, `None` if unmined
    /// (or unknown). A tx mined at `height` already implies a tip at least
    /// that deep, so before the first `Tip` event its count is 1.
    pub fn confirms(&self, txid: &Txid) -> Result<Option<u64>, LedgerError> {
        let height: Option<i64> = self
            .db
            .conn()
            .query_row(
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

    /// Every tracked coin (including spent ones, for history).
    pub fn utxos(&self) -> Result<Vec<UtxoView>, LedgerError> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(
            "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, spent_by_txid, spent_by_vin
             FROM utxos ORDER BY txid, vout",
        )?;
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
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut rows = Vec::with_capacity(raw.len());
        for (txid_bytes, vout, address, amount, status, height, coinbase, spent_txid, spent_vin) in
            raw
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
            });
        }
        Ok(rows)
    }

    // ── event handlers ────────────────────────────────────────────────────

    fn on_seen(&self, tx: &RawTx, peers: u32, conn: &Connection) -> Result<(), LedgerError> {
        if !relevant_on(conn, &self.params, tx)? {
            return Ok(());
        }
        let txid = tx.txid();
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
                    amount_in,
                    amount_out,
                    fee,
                    relay,
                },
            )?;
        }
        upsert_incoming_utxos(conn, &self.params, tx, status)?;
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
                        amount_in,
                        amount_out,
                        fee,
                        relay,
                    },
                )?;
            }
            Some(_) => {}
        }
        upsert_incoming_utxos(conn, &self.params, tx, status)?;
        if status == TxStatus::Pending {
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
    ) -> Result<(), LedgerError> {
        let txid = tx.txid();
        let existing = load_tx_row(conn, &txid)?;
        if existing.is_none() && !relevant_on(conn, &self.params, tx)? {
            return Ok(());
        }
        let (amount_in, amount_out, fee) = amounts_for(conn, tx)?;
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
                        time: now,
                        first_seen: now,
                        amount_in,
                        amount_out,
                        fee,
                        relay: 0,
                    },
                )?;
            }
            Some(row) if matches!(row.status, TxStatus::Unverified | TxStatus::Pending) => {
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        amount_in,
                        amount_out,
                        fee,
                        relay: row.relay_peer_count,
                    },
                )?;
            }
            Some(row) if row.status == TxStatus::Confirmed => {
                // Re-placed by a reorg (B1-2 owns the rollback side).
                update_tx_row(
                    conn,
                    &txid,
                    &TxUpdate {
                        status: TxStatus::Confirmed,
                        height: Some(height as i64),
                        block_hash: Some(bh.clone()),
                        amount_in,
                        amount_out,
                        fee,
                        relay: row.relay_peer_count,
                    },
                )?;
            }
            // Final (and B1-2 states): untouched by a re-announcement.
            Some(_) => {}
        }

        // Mark our coins as spent by this tx (only once mined — a conflicting
        // unconfirmed spend never touches them).
        let spent = txid.as_bytes().to_vec();
        for (vin, input) in tx.inputs.iter().enumerate() {
            let po = input.prev_out;
            conn.execute(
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
        upsert_mined_utxos(conn, &self.params, tx, height)?;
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

        // Final rule (PLAN §5.13): depth ≥ 6 with the PoW frontier covering
        // the 6th confirmation, or a ChainLock at/above the tx's height.
        let mut stmt = conn.prepare(
            "SELECT txid, height FROM transactions WHERE status = 'Confirmed' AND height IS NOT NULL",
        )?;
        let rows: Vec<(Vec<u8>, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (txid_bytes, h) in rows {
            let h = h as u64;
            let confs = height.saturating_sub(h) + 1;
            let pow_ok = confs >= FINALITY_DEPTH
                && pow_verified_through >= h.saturating_add(FINALITY_DEPTH - 1);
            let cl_ok = chainlocked_height.is_some_and(|cl| cl >= h);
            if pow_ok || cl_ok {
                conn.execute(
                    "UPDATE transactions SET status = 'Final' WHERE txid = ?1",
                    params![txid_bytes],
                )?;
                conn.execute(
                    "UPDATE utxos SET status = 'Final' WHERE txid = ?1 AND status = 'Confirmed'",
                    params![txid_bytes],
                )?;
            }
        }
        Ok(chain)
    }

    // ── balance helpers ───────────────────────────────────────────────────

    /// Is this unconfirmed coin our own change? The tx must spend one of our
    /// coins (so it is ours) and the output must land on an internal-chain
    /// (change) address (PLAN §6.5: chain 1 = internal).
    fn is_own_change(&self, row: &UtxoView, conn: &Connection) -> Result<bool, LedgerError> {
        let chain: Option<i64> = conn
            .query_row(
                "SELECT chain FROM addresses WHERE address = ?1",
                params![row.address],
                |r| r.get(0),
            )
            .optional()?;
        if chain != Some(1) {
            return Ok(false);
        }
        let raw: Vec<u8> = conn
            .query_row(
                "SELECT raw FROM transactions WHERE txid = ?1",
                params![row.txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| LedgerError::Corrupt("own-change tx row missing raw".into()))?;
        let tx = decode_tx(&raw)?;
        for input in &tx.inputs {
            let held: bool = conn.query_row(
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
}

/// May this coin count toward Available? Non-coinbase coins always can;
/// coinbase/smartnode rewards only after [`COINBASE_MATURITY`] confirmations
/// (PLAN §5.13). An unmined coinbase row (a fake) never matures.
fn is_mature(row: &UtxoView, tip: Option<u64>) -> bool {
    if !row.is_coinbase {
        return true;
    }
    let Some(h) = row.height else {
        return false;
    };
    let Some(t) = tip else {
        return false;
    };
    t.saturating_sub(h) + 1 >= COINBASE_MATURITY
}

// ── shared SQL helpers ────────────────────────────────────────────────────

/// Is this tx relevant? It pays one of our addresses, or spends one of our
/// outpoints.
fn relevant_on(conn: &Connection, params: &Params, tx: &RawTx) -> Result<bool, LedgerError> {
    for out in &tx.outputs {
        if let Some(addr) = output_address(&out.script, params) {
            let known: bool = conn.query_row(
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
        let held: bool = conn.query_row(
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

fn hash_from_bytes(b: Vec<u8>, what: &str) -> Result<Txid, LedgerError> {
    match b.try_into() {
        Ok(arr) => Ok(Txid::from_stored(arr)),
        Err(_) => Err(LedgerError::Corrupt(format!("{what} must be 32 bytes"))),
    }
}

fn load_tx_row(conn: &Connection, txid: &Txid) -> Result<Option<TxRow>, LedgerError> {
    let row: Option<(String, i64)> = conn
        .query_row(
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
    conn.execute(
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
    conn.execute(
        "UPDATE transactions SET status = ?2, height = ?3, block_hash = ?4,
           amount_in_sat = ?5, amount_out_sat = ?6, fee_sat = ?7, relay_peer_count = ?8
         WHERE txid = ?1",
        params![
            txid.as_bytes().to_vec(),
            v.status.db(),
            v.height,
            v.block_hash.clone(),
            v.amount_in as i64,
            v.amount_out as i64,
            v.fee as i64,
            v.relay
        ],
    )?;
    Ok(())
}

fn amounts_for(conn: &Connection, tx: &RawTx) -> Result<(u64, u64, u64), LedgerError> {
    let amount_out: u64 = tx.outputs.iter().map(|o| o.value).sum();
    let mut amount_in = 0u64;
    for input in &tx.inputs {
        let amt: Option<i64> = conn
            .query_row(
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

/// Record the outputs of `tx` that pay our addresses (while unconfirmed, so
/// no height). `INSERT OR IGNORE`: an existing row keeps its (further-along)
/// state; explicit transitions happen in `on_mined` / `on_tip`.
fn upsert_incoming_utxos(
    conn: &Connection,
    params: &Params,
    tx: &RawTx,
    status: TxStatus,
) -> Result<(), LedgerError> {
    let is_coinbase = if tx.tx_type == TX_TYPE_COINBASE { 1 } else { 0 };
    for (vout, out) in tx.outputs.iter().enumerate() {
        let Some(addr) = output_address(&out.script, params) else {
            continue;
        };
        let known: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
            params![addr],
            |r| r.get(0),
        )?;
        if known {
            conn.execute(
                "INSERT OR IGNORE INTO utxos (txid, vout, address, amount_sat, height, status, flags, is_coinbase)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, 0, ?6)",
                params![
                    tx.txid().as_bytes().to_vec(),
                    vout as i64,
                    addr,
                    out.value as i64,
                    status.db(),
                    is_coinbase
                ],
            )?;
        }
    }
    Ok(())
}

/// Record the outputs of a mined tx as Confirmed at `height`; an existing
/// unconfirmed row moves forward, a row already Confirmed/Final is left
/// alone (no demotion).
fn upsert_mined_utxos(
    conn: &Connection,
    params: &Params,
    tx: &RawTx,
    height: u64,
) -> Result<(), LedgerError> {
    let is_coinbase = if tx.tx_type == TX_TYPE_COINBASE { 1 } else { 0 };
    for (vout, out) in tx.outputs.iter().enumerate() {
        let Some(addr) = output_address(&out.script, params) else {
            continue;
        };
        let known: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
            params![addr],
            |r| r.get(0),
        )?;
        if known {
            conn.execute(
                "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags, is_coinbase)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'Confirmed', 0, ?6)
                 ON CONFLICT(txid, vout) DO UPDATE SET status = 'Confirmed', height = excluded.height
                 WHERE utxos.status IN ('Unverified', 'Pending')",
                params![
                    tx.txid().as_bytes().to_vec(),
                    vout as i64,
                    addr,
                    out.value as i64,
                    height as i64,
                    is_coinbase
                ],
            )?;
        }
    }
    Ok(())
}

fn sync_utxo_status(
    conn: &Connection,
    txid: &Txid,
    from: TxStatus,
    to: TxStatus,
) -> Result<(), LedgerError> {
    conn.execute(
        "UPDATE utxos SET status = ?2 WHERE txid = ?1 AND status = ?3",
        params![txid.as_bytes().to_vec(), to.db(), from.db()],
    )?;
    Ok(())
}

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
        conn.execute(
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
            .query_row(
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
