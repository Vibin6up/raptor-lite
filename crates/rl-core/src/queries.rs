//! Queries over the ledger (PLAN §4.7 rows 526/531/536/541/574) — P3-B4-1.
//!
//! Every query row reads B1's ledger state. `history` and `tx_detail`
//! walk the `transactions`/`utxos` tables; `futures` lists the ledger's
//! unspent `FLAG_FUTURE_LOCKED` coins; `assets` aggregates the ledger's
//! unspent, live asset coins into one `AssetBalance` per asset id
//! (P4-B2-1);
//! `set_settings` persists into the shared `settings` table that
//! [`crate::send::draft_send`] reads. Each operation opens a read-only
//! [`Ledger`] on the wallet's WAL file (the per-op pattern from
//! `send.rs`, P3-B3-2) and drops it before returning.
//!
//! Contract change (card P3-B4-1, approved decision 1): the api
//! [`crate::api::TxStatus`] gains `Unverified`, `Conflicted` and
//! `Dropped`; `Unconfirmed` is documented as "Pending"; `Final` per
//! PLAN §5.13. [`map_status`] is the single ledger → api mapping — the
//! ledger's `Pending` is the api's `Unconfirmed`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash160;
use rl_primitives::script::Script;
use rl_primitives::tx::{FutureTx, RawTx, Txid};
use rl_wallet::ledger::{Ledger, LedgerError, TxStatus as LedgerStatus};
use rusqlite::{Connection, OptionalExtension, params};

use crate::Address;
use crate::api::{
    AssetBalance, CoreError, FutureLock, HistoryQuery, ScriptView, Settings, TxDetail, TxStatus,
    TxSummary,
};
use crate::core::map_store;
use crate::send::FEE_RATE_KEY;
use crate::wallet_runtime::CoreRuntime;

/// Type-7 special tx (spec 04 §3.5 / spec 05): futures.
const TX_TYPE_FUTURE: u16 = 7;

/// Settings key for the `paranoid` flag (PLAN §4.7 `Settings`); the fee
/// rate key is [`FEE_RATE_KEY`] in `crate::send` (shared with the reader).
pub(crate) const PARANOID_KEY: &str = "settings/paranoid";

/// The `settings/services/*` keys persisted by [`set_settings`]
/// (P4-B4-1 contract change; PLAN §6.10). One key per `ServicesSettings`
/// field, the same shape as the fee/paranoid keys above.
pub(crate) const SERVICE_FIAT_PRICE_KEY: &str = "settings/services/fiat_price";
pub(crate) const SERVICE_FIAT_CURRENCY_KEY: &str = "settings/services/fiat_currency";
pub(crate) const SERVICE_UPDATE_CHECK_KEY: &str = "settings/services/update_check";
pub(crate) const SERVICE_IPFS_PREVIEWS_KEY: &str = "settings/services/ipfs_previews";
pub(crate) const SERVICE_IPFS_GATEWAY_KEY: &str = "settings/services/ipfs_gateway";

// ---------------------------------------------------------------------------
// mapping (contract change)

/// The one ledger → api status map (contract change, card P3-B4-1). The
/// ledger's `Pending` is the api's `Unconfirmed` (displayed "Pending",
/// PLAN §6.3); the three added variants carry over one-to-one.
fn map_status(s: LedgerStatus) -> TxStatus {
    match s {
        LedgerStatus::Unverified => TxStatus::Unverified,
        LedgerStatus::Pending => TxStatus::Unconfirmed,
        LedgerStatus::Instant => TxStatus::Instant,
        LedgerStatus::Confirmed => TxStatus::Confirmed,
        LedgerStatus::Final => TxStatus::Final,
        LedgerStatus::Conflicted => TxStatus::Conflicted,
        LedgerStatus::Dropped => TxStatus::Dropped,
    }
}

/// The PLAN §6.4 → frozen `Balances` mapping (card P3-B4-1): Available →
/// `confirmed_sats`, Pending → `unconfirmed_sats`, Locked →
/// `future_locked_sats`. The ledger's `instant` subtotal rides inside
/// Available — the api struct has no field for it.
/// Consumed by P3-B4-2's SPV runtime (`spv::SpvRuntime` emits
/// `BalanceChanged` after every applied ledger event) and by the unit
/// test below.
pub(crate) fn map_balances(b: rl_wallet::ledger::Balances) -> crate::api::Balances {
    crate::api::Balances {
        confirmed_sats: b.available,
        unconfirmed_sats: b.pending,
        future_locked_sats: b.locked,
    }
}

// ---------------------------------------------------------------------------
// shared plumbing

/// Open a read-only [`Ledger`] on the wallet's WAL file (B3-2 pattern).
pub(crate) fn open_ledger(rt: &CoreRuntime) -> Result<Ledger, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let path = db.path();
    Ledger::open(path, rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))
}

fn db_err(e: rusqlite::Error) -> CoreError {
    CoreError::Io(e.to_string())
}

fn map_ledger(e: LedgerError) -> CoreError {
    CoreError::Other(e.to_string())
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A stored `transactions.txid` blob (32 raw bytes, stored order) → [`Txid`].
fn txid_from_bytes(bytes: &[u8]) -> Result<Txid, CoreError> {
    let arr: Result<&[u8; 32], _> = bytes.try_into();
    arr.map(|a| Txid::from_stored(*a))
        .map_err(|_| CoreError::Other(format!("corrupt txid blob ({} bytes)", bytes.len())))
}

/// Decode a stored `raw` blob; `None` when the column is NULL.
pub(crate) fn decode_raw(raw: &Option<Vec<u8>>, txid: &Txid) -> Result<Option<RawTx>, CoreError> {
    match raw {
        None => Ok(None),
        Some(b) => RawTx::decode(&mut Decoder::new(b))
            .map(Some)
            .map_err(|e| CoreError::Other(format!("tx {txid}: undecodable raw: {e}"))),
    }
}

/// `address_book` as address → label (the history label source).
fn load_labels(conn: &Connection) -> Result<HashMap<String, String>, CoreError> {
    let mut stmt = conn
        .prepare("SELECT address, label FROM address_book")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    Ok(rows.into_iter().collect())
}

/// True when `addr` is a derived address of this wallet (`addresses` table).
fn is_known_address(conn: &Connection, addr: &str) -> Result<bool, CoreError> {
    let known: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?1)",
            params![addr],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    Ok(known)
}

/// A P2PKH/P2SH output script to its address (the ledger's `output_address`
/// rule; an asset-transfer output is represented by the payee of its 25-byte
/// P2PKH prefix, spec 06 §3.6).
fn script_addr_enum(script: &[u8]) -> Option<Address> {
    let s = Script::new(script.to_vec());
    if s.is_asset_script() {
        if !(script.len() >= 25
            && script[0] == 0x76
            && script[1] == 0xa9
            && script[2] == 0x14
            && script[23] == 0x88
            && script[24] == 0xac)
        {
            return None;
        }
        let h: [u8; 20] = script[3..23].try_into().ok()?;
        return Some(Address::p2pkh(Hash160::from_stored(h)));
    }
    if s.is_p2pkh() && script.len() == 25 {
        let h: [u8; 20] = script[3..23].try_into().ok()?;
        Some(Address::p2pkh(Hash160::from_stored(h)))
    } else if s.is_p2sh() && script.len() == 23 {
        let h: [u8; 20] = script[2..22].try_into().ok()?;
        Some(Address::p2sh(Hash160::from_stored(h)))
    } else {
        None
    }
}

/// `(received, spent)` for a tx — mirrors the ledger's `amounts_for`:
/// received = everything the tx pays our addresses (its own `utxos` rows),
/// spent = the value of the tracked coins it consumes.
fn amounts_for(
    conn: &Connection,
    txid_bytes: &[u8],
    tx: Option<&RawTx>,
) -> Result<(u64, u64), CoreError> {
    let received: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE txid = ?1",
            params![txid_bytes.to_vec()],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    let mut spent = 0u64;
    if let Some(tx) = tx {
        for inp in &tx.inputs {
            let amt: Option<i64> = conn
                .query_row(
                    "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                    params![
                        inp.prev_out.txid.as_bytes().to_vec(),
                        inp.prev_out.vout as i64
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(a) = amt {
                spent = spent.saturating_add(a as u64);
            }
        }
    }
    Ok((received as u64, spent))
}

/// The first output address of `tx` that carries an `address_book` label.
fn first_labeled_output(
    tx: &RawTx,
    params: &crate::Params,
    labels: &HashMap<String, String>,
) -> Option<String> {
    tx.outputs.iter().find_map(|out| {
        script_addr_enum(&out.script).and_then(|a| labels.get(&a.display(params)).cloned())
    })
}

/// Asset ids involved in a tx: the coins it paid (their `utxos.asset_id`)
/// plus the transfer data of its own asset outputs. Lowercased, deduped.
fn asset_ids(
    conn: &Connection,
    txid_bytes: &[u8],
    tx: Option<&RawTx>,
) -> Result<Vec<String>, CoreError> {
    let mut ids: Vec<String> = Vec::new();
    let mut stmt = conn
        .prepare("SELECT DISTINCT asset_id FROM utxos WHERE txid = ?1 AND asset_id IS NOT NULL")
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![txid_bytes.to_vec()], |r| r.get::<_, String>(0))
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    for id in rows {
        let l = id.to_ascii_lowercase();
        if !ids.contains(&l) {
            ids.push(l);
        }
    }
    if let Some(tx) = tx {
        for out in &tx.outputs {
            let s = Script::new(out.script.clone());
            if s.is_asset_script()
                && let Ok(t) = s.asset_transfer()
            {
                let l = t.asset_id.to_ascii_lowercase();
                if !ids.contains(&l) {
                    ids.push(l);
                }
            }
        }
    }
    Ok(ids)
}

// ---------------------------------------------------------------------------
// 526 — history

/// One raw `transactions` row: (txid bytes, raw body, status text, height,
/// time) — decoded row by row so one corrupt body never sinks the list.
type RawTxRow = (Vec<u8>, Option<Vec<u8>>, String, Option<i64>, i64);

/// Transaction history rows matching `q` (api.rs row 526), newest first.
///
/// Filters per [`HistoryQuery`]: inclusive timestamp window (`from`/`to`
/// against the stored `time`), exact label (the first output address found
/// in the wallet's `address_book`), one asset — `asset_id: None` is base
/// RTM (entries with no asset-transfer involvement), `Some(hex)` matches
/// entries involving that asset (case-insensitive hex) — and the row cap.
pub(crate) fn history(rt: &CoreRuntime, q: &HistoryQuery) -> Result<Vec<TxSummary>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    let labels = load_labels(conn)?;

    let mut stmt = conn
        .prepare(
            "SELECT txid, raw, status, height, time FROM transactions \
             ORDER BY time DESC, txid DESC",
        )
        .map_err(db_err)?;
    let rows: Vec<RawTxRow> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;

    let limit = q.limit.map(|l| l as usize).unwrap_or(usize::MAX);
    let mut out: Vec<TxSummary> = Vec::with_capacity(rows.len().min(limit));
    for (txid_bytes, raw, _status_text, height, time) in &rows {
        let txid = txid_from_bytes(txid_bytes)?;
        let Some(status) = ledger.status_of(&txid).map_err(map_ledger)? else {
            // Vanished between the SELECT and the lookup (concurrent apply).
            continue;
        };
        let raw_tx = decode_raw(raw, &txid)?;
        let (received, spent) = amounts_for(conn, txid_bytes, raw_tx.as_ref())?;
        let label = raw_tx
            .as_ref()
            .and_then(|t| first_labeled_output(t, &rt.params, &labels));
        let assets = asset_ids(conn, txid_bytes, raw_tx.as_ref())?;

        if let Some(from) = q.from
            && *time < from
        {
            continue;
        }
        if let Some(to) = q.to
            && *time > to
        {
            continue;
        }
        if let Some(want) = &q.label
            && label.as_deref() != Some(want.as_str())
        {
            continue;
        }
        let involves = |want: &str| assets.iter().any(|a| a == &want.to_ascii_lowercase());
        match &q.asset_id {
            Some(want) if involves(want) => {}
            None if assets.is_empty() => {} // base RTM entry
            _ => continue,
        }

        out.push(TxSummary {
            txid,
            height: height.map(|h| h as u32),
            timestamp: *time,
            status: map_status(status),
            net_sats: received as i64 - spent as i64,
            label,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 531 — tx_detail

/// Full detail for `txid` (api.rs row 531); `Ok(None)` when the ledger
/// never saw the tx.
///
/// Fee math from known inputs: `miner_fee_sats` is `sum(inputs) −
/// sum(outputs)` when every input's value is known to the ledger, else
/// `None`. An unknown input shows an empty script and no value.
/// `special_fee_sats` stays `None` in v0 — futures/assets arrive in P4.
pub(crate) fn tx_detail(rt: &CoreRuntime, txid: Txid) -> Result<Option<TxDetail>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    let bytes = txid.as_bytes().to_vec();

    let row: Option<(Option<Vec<u8>>, Option<i64>, i64)> = conn
        .query_row(
            "SELECT raw, height, time FROM transactions WHERE txid = ?1",
            params![bytes],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((raw, height, time)) = row else {
        return Ok(None);
    };
    let Some(status) = ledger.status_of(&txid).map_err(map_ledger)? else {
        return Ok(None);
    };
    // The body is mandatory here: without it the detail is a fiction.
    let raw_tx = match &raw {
        Some(b) => RawTx::decode(&mut Decoder::new(b))
            .map_err(|e| CoreError::Other(format!("tx {txid}: undecodable raw: {e}")))?,
        None => return Err(CoreError::Other(format!("tx {txid}: raw bytes missing"))),
    };

    let labels = load_labels(conn)?;
    let (received, spent) = amounts_for(conn, &bytes, Some(&raw_tx))?;
    let label = first_labeled_output(&raw_tx, &rt.params, &labels);

    let mut sum_in = 0u64;
    let mut sum_out = 0u64;
    let mut all_inputs_known = true;
    let mut inputs = Vec::with_capacity(raw_tx.inputs.len());
    for inp in &raw_tx.inputs {
        let prev = &inp.prev_out;
        let coin: Option<(i64, String)> = conn
            .query_row(
                "SELECT amount_sat, address FROM utxos WHERE txid = ?1 AND vout = ?2",
                params![prev.txid.as_bytes().to_vec(), prev.vout as i64],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        match coin {
            Some((amt, addr)) => {
                sum_in = sum_in.saturating_add(amt as u64);
                let addr_enum = Address::parse(&addr, &rt.params).ok();
                inputs.push(ScriptView {
                    script: prev_script(conn, prev, addr_enum.as_ref())?,
                    address: addr_enum,
                    value_sats: Some(amt as u64),
                    is_ours: true, // the coin is tracked — it pays a known address
                    asset: None,   // asset transfer data rides outputs (spec 06)
                });
            }
            None => {
                all_inputs_known = false;
                inputs.push(ScriptView {
                    script: Vec::new(),
                    address: None,
                    value_sats: None,
                    is_ours: false,
                    asset: None,
                });
            }
        }
    }

    let mut outputs = Vec::with_capacity(raw_tx.outputs.len());
    for out in &raw_tx.outputs {
        sum_out = sum_out.saturating_add(out.value);
        let s = Script::new(out.script.clone());
        let asset = if s.is_asset_script() {
            s.asset_transfer().ok()
        } else {
            None
        };
        let addr = script_addr_enum(&out.script);
        let is_ours = addr
            .as_ref()
            .map(|a| is_known_address(conn, &a.display(&rt.params)))
            .transpose()?
            .unwrap_or(false);
        outputs.push(ScriptView {
            script: out.script.clone(),
            address: addr,
            value_sats: Some(out.value),
            is_ours,
            asset,
        });
    }

    let summary = TxSummary {
        txid,
        height: height.map(|h| h as u32),
        timestamp: time,
        status: map_status(status),
        net_sats: received as i64 - spent as i64,
        label,
    };
    let miner_fee_sats = all_inputs_known.then(|| sum_in.saturating_sub(sum_out));
    Ok(Some(TxDetail {
        summary,
        inputs,
        outputs,
        miner_fee_sats,
        special_fee_sats: None,
    }))
}

/// The exact prev-output script when the creating tx's body is stored;
/// otherwise the canonical script rebuilt from the stored address
/// (P2PKH/P2SH are the only forms the ledger stores).
fn prev_script(
    conn: &Connection,
    prev: &rl_primitives::tx::OutPoint,
    addr: Option<&Address>,
) -> Result<Vec<u8>, CoreError> {
    let raw: Option<Vec<u8>> = conn
        .query_row(
            "SELECT raw FROM transactions WHERE txid = ?1",
            params![prev.txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if let Some(bytes) = raw
        && let Ok(tx) = RawTx::decode(&mut Decoder::new(&bytes))
        && let Some(out) = tx.outputs.get(prev.vout as usize)
    {
        return Ok(out.script.clone());
    }
    match addr {
        Some(Address::P2pkh(h)) => {
            let h = h.as_bytes();
            let mut s = Vec::with_capacity(25);
            s.extend_from_slice(&[0x76, 0xa9, 0x14]);
            s.extend_from_slice(h);
            s.extend_from_slice(&[0x88, 0xac]);
            Ok(s)
        }
        Some(Address::P2sh(h)) => {
            let h = h.as_bytes();
            let mut s = Vec::with_capacity(23);
            s.extend_from_slice(&[0xa9, 0x14]);
            s.extend_from_slice(h);
            s.push(0x87);
            Ok(s)
        }
        // No body, no parseable address: best effort empty (unknown input).
        _ => Ok(Vec::new()),
    }
}

// ---------------------------------------------------------------------------
// 541 — futures (v0: the ledger's FutureLocked coins)

/// Future locks with countdown state (api.rs row 541, §6.7). v0 is the
/// ledger's unspent `FLAG_FUTURE_LOCKED` coins: triggers decode from each
/// coin's creating future tx (`-1` disables a trigger → `None`), and
/// `spendable` follows the ledger's `validateFutureCoin` rule — either
/// trigger fires (PLAN §3.5). An unknown payload stays locked
/// (conservative: Locked is the safe side).
pub(crate) fn futures(rt: &CoreRuntime) -> Result<Vec<FutureLock>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    let tip = ledger.chain().tip_height;
    let views = ledger.utxos().map_err(map_ledger)?;
    let now = now_unix_secs();

    let mut out = Vec::new();
    for v in views {
        if !v.is_future_locked() || v.spent_by.is_some() {
            continue;
        }
        let t = future_triggers(conn, &v.txid)?;
        let (maturity, lock_time, raw_triggers) = (t.maturity, t.lock_time, t.raw);
        let confirmed_time: Option<i64> = conn
            .query_row(
                "SELECT time FROM transactions WHERE txid = ?1",
                params![v.txid.as_bytes().to_vec()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let spendable = match raw_triggers {
            Some((m, l)) => {
                let mut ok = false;
                // Mirrors `Ledger::future_unlocked`: both triggers need the
                // coin's confirmed height; the time trigger additionally
                // needs the confirmed time.
                if m >= 0
                    && let (Some(h), Some(tip_h)) = (v.height, tip)
                {
                    ok = tip_h.saturating_sub(h) >= m as u64;
                }
                if !ok
                    && l >= 0
                    && let Some(at) = confirmed_time
                {
                    ok = now.saturating_sub(at) >= l as i64;
                }
                ok
            }
            None => false,
        };
        out.push(FutureLock {
            txid: v.txid,
            amount_sats: v.amount_sat,
            maturity,
            lock_time,
            confirmed_height: v.height.map(|h| h as u32),
            confirmed_time,
            spendable,
        });
    }
    out.sort_by(|a, b| a.txid.as_bytes().cmp(b.txid.as_bytes()));
    Ok(out)
}

/// Decoded future triggers for one coin. `None` fields mean "trigger
/// disabled" (`-1`); `raw` is `Some` only when a well-formed type-7
/// payload decoded (otherwise the coin stays locked — conservative).
#[derive(Debug)]
struct FutureTriggers {
    maturity: Option<i32>,
    lock_time: Option<i32>,
    raw: Option<(i32, i32)>,
}

impl FutureTriggers {
    /// Nothing decoded: the coin counts as locked.
    const DISABLED: Self = Self {
        maturity: None,
        lock_time: None,
        raw: None,
    };
}

/// `(maturity, lock_time, raw triggers)` for a coin's creating tx.
fn future_triggers(conn: &Connection, txid: &Txid) -> Result<FutureTriggers, CoreError> {
    let raw: Option<Vec<u8>> = conn
        .query_row(
            "SELECT raw FROM transactions WHERE txid = ?1",
            params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let Some(bytes) = raw else {
        return Ok(FutureTriggers::DISABLED);
    };
    let Ok(tx) = RawTx::decode(&mut Decoder::new(&bytes)) else {
        return Ok(FutureTriggers::DISABLED);
    };
    if tx.tx_type != TX_TYPE_FUTURE {
        return Ok(FutureTriggers::DISABLED);
    }
    match FutureTx::decode(&mut Decoder::new(&tx.extra_payload)) {
        Ok(p) => Ok(FutureTriggers {
            maturity: (p.maturity >= 0).then_some(p.maturity),
            lock_time: (p.lock_time >= 0).then_some(p.lock_time),
            raw: Some((p.maturity, p.lock_time)),
        }),
        Err(_) => Ok(FutureTriggers::DISABLED),
    }
}

// ---------------------------------------------------------------------------
// 574 — set_settings

/// Persist wallet settings (api.rs row 574). The fee rate lands on
/// [`FEE_RATE_KEY`] — `None` clears it (an empty value is read back as
/// "no setting" by `draft_send`'s `settings_fee`, so the NORMAL preset
/// applies again); the `paranoid` flag lands on [`PARANOID_KEY`] (read by
/// the PoW policy, P3-A). The outbound-service settings (P4-B4-1 contract
/// change) land on the five `settings/services/*` keys — one per
/// `ServicesSettings` field, always written (no clearing concept: the
/// wallet always has a complete `ServicesSettings`).
pub(crate) fn set_settings(rt: &mut CoreRuntime, s: &Settings) -> Result<(), CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let fee = s
        .fee_rate_sats_per_vb
        .map(|v| v.to_string())
        .unwrap_or_default();
    db.settings_set(FEE_RATE_KEY, &fee).map_err(map_store)?;
    db.settings_set(PARANOID_KEY, if s.paranoid { "1" } else { "0" })
        .map_err(map_store)?;
    let sv = &s.services;
    db.settings_set(
        SERVICE_FIAT_PRICE_KEY,
        if sv.fiat_price { "1" } else { "0" },
    )
    .map_err(map_store)?;
    db.settings_set(SERVICE_FIAT_CURRENCY_KEY, &sv.fiat_currency)
        .map_err(map_store)?;
    db.settings_set(
        SERVICE_UPDATE_CHECK_KEY,
        if sv.update_check { "1" } else { "0" },
    )
    .map_err(map_store)?;
    db.settings_set(SERVICE_IPFS_PREVIEWS_KEY, sv.ipfs_previews.as_str())
        .map_err(map_store)?;
    db.settings_set(SERVICE_IPFS_GATEWAY_KEY, &sv.ipfs_gateway)
        .map_err(map_store)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 536 — assets (P4-B2-1)

/// Base units per whole RTM coin (Core `COIN`); a unique asset's `nAmount`
/// counts ids as `nAmount / COIN` (spec 06 unique-ID ranges).
const COIN: i64 = 100_000_000;

/// Per-asset holdings (api.rs row 536, spec 06): the ledger's unspent,
/// live asset coins — exactly the selectable set (unspent rows in a live
/// state, Fable F17) — aggregated into one [`AssetBalance`] per asset id:
/// `balance` sums the base-unit amounts; a unique coin contributes the
/// range `[unique_id, unique_id + amount / COIN)` and adjacent or
/// overlapping ranges merge. `unique_ids` is the merged ranges as flat
/// `[start, end, …]` pairs (end exclusive). `meta` is filled from the
/// resolver's cache (P4-A3, the `asset_meta` table): a held asset with
/// a cached row whose source carried decimals shows it; without a
/// resolved row it stays `None`. Rows flagged `FLAG_ASSET` whose
/// transfer does not parse contribute nothing (no id to hold).
pub(crate) fn assets(rt: &CoreRuntime) -> Result<Vec<AssetBalance>, CoreError> {
    let _db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let views = ledger.selectable_utxos().map_err(map_ledger)?;

    let mut balances: HashMap<String, i64> = HashMap::new();
    let mut ranges: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
    for v in views.iter().filter(|v| v.is_asset()) {
        let (Some(asset_id), Some(amount)) = (v.asset_id.clone(), v.asset_amount) else {
            continue;
        };
        let held = balances.entry(asset_id.clone()).or_insert(0);
        *held = held.saturating_add(amount);
        if let Some(id) = v.asset_unique_id {
            let len = (amount / COIN).max(0) as u64;
            ranges
                .entry(asset_id)
                .or_default()
                .push((id, id.saturating_add(len)));
        }
    }

    let mut ids: Vec<String> = balances.keys().cloned().collect();
    ids.sort();
    // P4-A3: fill `meta` from the resolver's cache (the `asset_meta`
    // table, migration 4) — a row without decimals yields `None`.
    let mut metas = load_asset_metas(_db.conn(), &ids)?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let merged = merge_unique_ranges(ranges.remove(&id).unwrap_or_default());
        let mut unique_ids = Vec::with_capacity(merged.len() * 2);
        for (s, e) in merged {
            unique_ids.push(s);
            unique_ids.push(e);
        }
        let balance = balances.remove(&id).unwrap_or(0);
        let meta = metas.remove(&id).and_then(|m| m.meta());
        out.push(AssetBalance {
            asset_id: id,
            meta,
            balance,
            unique_ids,
        });
    }
    Ok(out)
}

/// The resolver's cached rows (P4-A3, migration 4) for the given asset
/// ids — one `IN` query; ids without a cached row stay out of the map
/// (their `AssetBalance.meta` stays `None`).
fn load_asset_metas(
    db: &Connection,
    ids: &[String],
) -> Result<HashMap<String, crate::asset_meta::CachedMeta>, CoreError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = (1..=ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT asset_id, name, decimals, is_unique, reference_hash, source \
         FROM asset_meta WHERE asset_id IN ({placeholders})"
    );
    let mut stmt = db.prepare(&sql).map_err(db_err)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(ids.iter().map(String::as_str)),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .map_err(db_err)?;
    let mut out = HashMap::new();
    for row in rows {
        let (asset_id, name, decimals, is_unique, reference_hash, source) = row.map_err(db_err)?;
        let source = source
            .parse::<crate::asset_meta::MetaSource>()
            .map_err(|e: String| {
                CoreError::Io(format!("corrupt asset_meta source {source:?}: {e}"))
            })?;
        out.insert(
            asset_id.clone(),
            crate::asset_meta::CachedMeta {
                asset_id,
                name,
                decimals: decimals.map(|d| d as u8),
                unique: is_unique != 0,
                reference_hash: (!reference_hash.is_empty()).then_some(reference_hash),
                source,
            },
        );
    }
    Ok(out)
}

/// Row P4-A3 (PLAN §6.8): the cached ladder rung that produced the
/// metadata row for one asset id — `None` when the wallet has no
/// resolved row for it. [`crate::api::Core::draft_asset_send`] (P4-B3-2)
/// consumes this: an asset send is refused unless the source is
/// `Verified` (sending stays disabled until the decimals come from a
/// verified source, PLAN §6.8).
pub(crate) fn asset_meta_source(
    rt: &CoreRuntime,
    asset_id: &str,
) -> Result<Option<crate::asset_meta::MetaSource>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    crate::asset_meta::cache_get(db.conn(), asset_id)
        .map(|row| row.map(|m| m.source))
        .map_err(|e| CoreError::Io(e.to_string()))
}

/// Merge unique-id ranges `[start, end)` (spec 06): adjacent (`start ==
/// end`) or overlapping ranges fold into one; the result is ascending and
/// disjoint.
fn merge_unique_ranges(mut rs: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    rs.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(rs.len());
    for (s, e) in rs {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

// ---------------------------------------------------------------------------
// P3-B4-3 — event payloads (row 492 `TxChanged`)

/// The `transactions` row shape behind [`summary_for`] (clippy keeps the
/// tuple out of the signature, cf. [`RawTxRow`]).
type TxSummaryRow = (Vec<u8>, Option<Vec<u8>>, Option<i64>, i64);

/// The full [`TxSummary`] for a known txid, read from the ledger: the
/// `Event::TxChanged` payload. Callers run it *after* the ledger apply so
/// the fields reflect the new state (a rolled-back tx comes back with
/// `height: None` and `Unconfirmed`).
pub(crate) fn summary_for(ledger: &Ledger, txid: &Txid) -> Result<TxSummary, CoreError> {
    let conn = ledger.db().conn();
    let labels = load_labels(conn)?;
    let row: Option<TxSummaryRow> = conn
        .prepare("SELECT txid, raw, height, time FROM transactions WHERE txid = ?1")
        .map_err(db_err)?
        .query_row(params![txid.as_bytes()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
        .map_err(db_err)?;
    let (txid_bytes, raw, height, time) = row.ok_or_else(|| {
        CoreError::Other(format!(
            "tx vanished between apply and summary read: {txid}"
        ))
    })?;
    let status = ledger
        .status_of(txid)
        .map_err(map_ledger)?
        .ok_or_else(|| CoreError::Other("txid row has no status".into()))?;
    let raw_tx = decode_raw(&raw, txid)?;
    let (received, spent) = amounts_for(conn, &txid_bytes, raw_tx.as_ref())?;
    let label = raw_tx
        .as_ref()
        .and_then(|t| first_labeled_output(t, &ledger.params(), &labels));
    Ok(TxSummary {
        txid: *txid,
        height: height.map(|h| h as u32),
        timestamp: time,
        status: map_status(status),
        net_sats: received as i64 - spent as i64,
        label,
    })
}

/// The txids the ledger's reorg to `fork_height` will roll back to
/// Pending — everything mined above the fork point (ledger `on_reorg`).
/// Captured *before* the apply: afterwards those rows have lost their
/// height and are indistinguishable from ordinary pending txs.
pub(crate) fn rolled_back_txids(ledger: &Ledger, fork_height: u64) -> Result<Vec<Txid>, CoreError> {
    let conn = ledger.db().conn();
    let mut stmt = conn
        .prepare(
            "SELECT txid FROM transactions \
             WHERE height IS NOT NULL AND height > ?1 \
             ORDER BY height, txid",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![fork_height as i64], |r| r.get::<_, Vec<u8>>(0))
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    rows.into_iter().map(|b| txid_from_bytes(&b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_status_covers_all_seven_ledger_states() {
        assert_eq!(map_status(LedgerStatus::Unverified), TxStatus::Unverified);
        assert_eq!(map_status(LedgerStatus::Pending), TxStatus::Unconfirmed);
        assert_eq!(map_status(LedgerStatus::Instant), TxStatus::Instant);
        assert_eq!(map_status(LedgerStatus::Confirmed), TxStatus::Confirmed);
        assert_eq!(map_status(LedgerStatus::Final), TxStatus::Final);
        assert_eq!(map_status(LedgerStatus::Conflicted), TxStatus::Conflicted);
        assert_eq!(map_status(LedgerStatus::Dropped), TxStatus::Dropped);
    }

    #[test]
    fn map_balances_folds_plan_64_into_the_api_shape() {
        let b = rl_wallet::ledger::Balances {
            available: 100,
            pending: 30,
            instant: 10, // rides inside available; no api field for it
            locked: 50,
        };
        let m = map_balances(b);
        assert_eq!(m.confirmed_sats, 100);
        assert_eq!(m.unconfirmed_sats, 30);
        assert_eq!(m.future_locked_sats, 50);
    }

    #[test]
    fn txid_from_bytes_round_trips_stored_order() {
        let t = Txid::of(&[0xab; 32]);
        let back = txid_from_bytes(t.as_bytes()).expect("32-byte blob parses");
        assert_eq!(back, t);
        assert!(txid_from_bytes(&[0u8; 31]).is_err());
    }
}
