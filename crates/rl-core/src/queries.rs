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

#[cfg(test)]
use std::collections::HashSet;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rl_primitives::asset_tx::{MintAssetTx, NewAssetTx};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash160;
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{FutureTx, RawTx, TxType, Txid};
use rl_wallet::ledger::{
    FLAG_FUTURE_LOCKED, Ledger, LedgerError, TxStatus as LedgerStatus, blob_list_json,
    change_counter,
};
use rl_wallet::smartnode::reward::{NodeSet, RewardKind, classify_reward};
use rusqlite::{Connection, OptionalExtension, params};

use crate::Address;
use crate::api::{
    AssetBalance, CoreError, Direction, FutureDirection, FutureLock, HistoryQuery, IssueKind,
    RewardTag, ScriptView, Settings, TxDetail, TxKind, TxKinds, TxStatus, TxSummary,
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
/// P6-AS11: the asset name check toggle — its OWN key, deliberately NOT a
/// `ServicesSettings` field (rl-gui builds that struct as a literal; adding
/// a field would break it). Read and written only by `crate::asset_names`
/// (default ON; a corrupt value fails closed to OFF).
pub(crate) const SERVICE_ASSET_NAME_CHECK_KEY: &str = "settings/services/asset_name_check";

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
/// `confirmed_sats`, Pending → `unconfirmed_sats`, Locked minus its
/// Maturing subtotal → `future_locked_sats`, Maturing → `maturing_sats`
/// (P6-X36: Home shows maturing rewards apart from futures). The ledger's
/// `instant` subtotal rides inside Available — the api struct has no field
/// for it.
/// Consumed by P3-B4-2's SPV runtime (`spv::SpvRuntime` emits
/// `BalanceChanged` after every applied ledger event) and by the unit
/// test below.
pub(crate) fn map_balances(b: rl_wallet::ledger::Balances) -> crate::api::Balances {
    crate::api::Balances {
        confirmed_sats: b.available,
        unconfirmed_sats: b.pending,
        // `maturing` is a subtotal of `locked`; saturating keeps a broken
        // invariant from wrapping into a huge number.
        future_locked_sats: b.locked.saturating_sub(b.maturing),
        maturing_sats: b.maturing,
    }
}

// ---------------------------------------------------------------------------
// shared plumbing

/// Open a read-only [`Ledger`] on the wallet's WAL file (B3-2 pattern).
pub(crate) fn open_ledger(rt: &CoreRuntime) -> Result<Ledger, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let path = db.path();
    // P6-V04-F1 (finding 012 item 4): a read-only runtime
    // (`crate::read_only`) reads through a SQLite read-only handle too.
    let ledger = if db.is_read_only() {
        Ledger::open_read_only(path, rt.params)
    } else {
        Ledger::open(path, rt.params)
    };
    ledger.map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))
}

fn db_err(e: rusqlite::Error) -> CoreError {
    CoreError::Io(e.to_string())
}

fn map_ledger(e: LedgerError) -> CoreError {
    CoreError::Other(e.to_string())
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
struct Labels {
    by_text: HashMap<String, String>,
    /// P2PKH (0) and P2SH (1) addresses by the hash an output pays
    /// ([`Labels::by_hash`]); `None` = by the text alone.
    by_hash: Option<HashMap<(u8, [u8; 20]), String>>,
}

impl Labels {
    fn key(a: &Address) -> Option<(u8, [u8; 20])> {
        match a {
            Address::P2pkh(h) => Some((0, *h.as_bytes())),
            Address::P2sh(h) => Some((1, *h.as_bytes())),
            Address::Bech32 { .. } => None,
        }
    }

    /// P6-X152: for a page of rows: without it every output of every row is
    /// written out as an address text (a checksum and a base58 each), most of
    /// a page's time when the transactions are big.
    fn by_hash(mut self, params: &Params) -> Labels {
        self.by_hash = Some(
            self.by_text
                .iter()
                .filter_map(|(text, label)| {
                    let a = Address::parse(text, params).ok()?;
                    let key = Self::key(&a)?;
                    // Only the text an output would show.
                    (a.display(params) == *text).then(|| (key, label.clone()))
                })
                .collect(),
        );
        self
    }

    fn get(&self, a: &Address, params: &Params) -> Option<&String> {
        match (&self.by_hash, Self::key(a)) {
            (Some(map), Some(k)) => map.get(&k),
            _ => self.by_text.get(&a.display(params)),
        }
    }
}

fn load_labels(conn: &Connection) -> Result<Labels, CoreError> {
    let mut stmt = conn
        .prepare("SELECT address, label FROM address_book")
        .map_err(db_err)?;
    let by_text = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)?;
    Ok(Labels {
        by_text,
        by_hash: None,
    })
}

/// One row through the connection's statement cache (P6-V41c, finding 069
/// item 5): the per-output, per-input and per-coin lookups below run in
/// loops, so SQLite parses each statement once instead of on every call.
fn cached_row<T, P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    f: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.prepare_cached(sql)?.query_row(params, f)
}

/// True when `addr` is a derived address of this wallet (`addresses` table).
fn is_known_address(conn: &Connection, addr: &str) -> Result<bool, CoreError> {
    let known: bool = cached_row(
        conn,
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

/// The address a standard P2PKH spend reveals (P6-M9, FINDINGS M12). A
/// light wallet has no previous output for a FOREIGN input, but Core's
/// P2PKH `scriptSig` is exactly `<sig> <pubkey>` — two direct pushes, a DER
/// signature (`0x30 …` + sighash byte) and a 33-byte compressed (`02`/`03`)
/// or 65-byte uncompressed (`04`) public key — and the coin it spends paid
/// `hash160(pubkey)`. Anything else (P2SH, multisig, coinbase, an empty or
/// malformed script) has no address here: `None`.
fn p2pkh_spender(script_sig: &[u8]) -> Option<Address> {
    let (sig, rest) = direct_push(script_sig)?;
    let (key, rest) = direct_push(rest)?;
    if !rest.is_empty() || sig.first() != Some(&0x30) {
        return None;
    }
    let key_ok = match key.len() {
        33 => key[0] == 0x02 || key[0] == 0x03,
        65 => key[0] == 0x04,
        _ => false,
    };
    key_ok.then(|| Address::p2pkh(Hash160::of(key)))
}

/// One direct push at the head of `script` (opcodes `0x01..=0x4b`: the
/// opcode is the length) → `(data, rest)`; any other opcode → `None`.
fn direct_push(script: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&op, rest) = script.split_first()?;
    let n = usize::from(op);
    if !(1..=0x4b).contains(&n) || rest.len() < n {
        return None;
    }
    Some(rest.split_at(n))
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
        .prepare_cached("SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE txid = ?1")
        .and_then(|mut stmt| stmt.query_row(params![txid_bytes.to_vec()], |r| r.get(0)))
        .map_err(db_err)?;
    let mut spent = 0u64;
    if let Some(tx) = tx {
        for inp in &tx.inputs {
            let amt: Option<i64> = conn
                .prepare_cached("SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2")
                .and_then(|mut stmt| {
                    stmt.query_row(
                        params![
                            inp.prev_out.txid.as_bytes().to_vec(),
                            inp.prev_out.vout as i64
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                })
                .map_err(db_err)?;
            if let Some(a) = amt {
                spent = spent.saturating_add(a as u64);
            }
        }
    }
    Ok((received as u64, spent))
}

/// The first output address of `tx` that carries an `address_book` label.
fn first_labeled_output(tx: &RawTx, params: &crate::Params, labels: &Labels) -> Option<String> {
    if labels.by_text.is_empty() {
        return None;
    }
    tx.outputs
        .iter()
        .find_map(|out| script_addr_enum(&out.script).and_then(|a| labels.get(&a, params).cloned()))
}

/// P6-V27 (consolidation spec §3.4): `tx` (whose txid bytes are `txid`) has
/// an input consolidation's shape: type 0, at least two inputs, every one a
/// coin of this wallet, and exactly one output, paying this wallet.
/// `own_coin(txid bytes, vout)` says whether the wallet tracks that coin (a
/// `utxos` row: it paid one of the wallet's addresses, derived or
/// imported), so the output test is `own_coin(txid, 0)`. The cheap shape
/// tests run first; a 1-input self-send is not a consolidation.
fn consolidation_shape(
    tx: &RawTx,
    txid: &[u8],
    mut own_coin: impl FnMut(&[u8], u32) -> Result<bool, CoreError>,
) -> Result<bool, CoreError> {
    if tx.tx_type != 0 || tx.inputs.len() < 2 || tx.outputs.len() != 1 {
        return Ok(false);
    }
    for inp in &tx.inputs {
        if !own_coin(inp.prev_out.txid.as_bytes(), inp.prev_out.vout)? {
            return Ok(false);
        }
    }
    own_coin(txid, 0)
}

/// True when the wallet tracks the coin `(txid, vout)` (a `utxos` row) —
/// [`consolidation_shape`]'s per-row lookup for the single-tx reads.
fn is_tracked_coin(conn: &Connection, txid: &[u8], vout: u32) -> Result<bool, CoreError> {
    cached_row(
        conn,
        "SELECT EXISTS(SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2)",
        params![txid.to_vec(), vout as i64],
        |r| r.get(0),
    )
    .map_err(db_err)
}

/// P6-X142: what a transaction is, from its own bytes ([`TxKind`]).
fn tx_kind(tx: Option<&RawTx>) -> TxKind {
    let Some(tx) = tx else {
        return TxKind::Rtm;
    };
    if tx.tx_type == TX_TYPE_FUTURE {
        return TxKind::Future;
    }
    let issue = matches!(tx.tx_type, 8..=10);
    if issue
        || tx
            .outputs
            .iter()
            .any(|o| Script::new(o.script.clone()).is_asset_script())
    {
        return TxKind::Asset;
    }
    TxKind::Rtm
}

/// The txids that can be of `kinds` (its `rtm` is off), as SQL: a future by
/// its type; an asset transaction by its type, or by the `rtm` mark of an
/// asset output's script somewhere in its body. [`tx_kind`] decides.
fn kind_candidates(kinds: TxKinds) -> String {
    let mut arms: Vec<&str> = Vec::new();
    if kinds.futures {
        arms.push("SELECT txid FROM transactions WHERE substr(raw, 3, 2) = x'0700'");
    }
    if kinds.assets {
        arms.push(
            "SELECT txid FROM transactions WHERE substr(raw, 3, 2) IN (x'0800', x'0900', x'0a00')",
        );
        arms.push("SELECT txid FROM transactions WHERE instr(raw, x'72746d') > 0");
    }
    if arms.is_empty() {
        arms.push("SELECT txid FROM transactions WHERE 0");
    }
    arms.join(" UNION ALL ")
}

/// P6-X142: which kinds of transaction the ledger holds: a future by its
/// type (bytes 3-4 of `raw`, as in [`fetch_history_page`]) or its flag, an
/// asset by a coin that carries one or by the issue types.
pub(crate) fn history_kinds(rt: &CoreRuntime) -> Result<TxKinds, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let conn = db.conn();
    let exists = |sql: &str| -> Result<bool, CoreError> {
        conn.query_row(sql, [], |r| r.get(0)).map_err(db_err)
    };
    Ok(TxKinds {
        rtm: exists("SELECT EXISTS (SELECT 1 FROM transactions)")?,
        futures: exists(&format!(
            "SELECT EXISTS (SELECT 1 FROM utxos WHERE (flags & {FLAG_FUTURE_LOCKED}) != 0)              OR EXISTS (SELECT 1 FROM transactions WHERE substr(raw, 3, 2) = x'0700')"
        ))?,
        assets: exists(
            "SELECT EXISTS (SELECT 1 FROM utxos WHERE asset_id IS NOT NULL) OR EXISTS              (SELECT 1 FROM transactions WHERE substr(raw, 3, 2) IN (x'0800', x'0900', x'0a00'))",
        )?,
    })
}

/// P6-AS8 (asset-create spec §3.4/§4): the issue kind of a decoded tx — an
/// asset create (raw `03 00 08 00`: version 3, type 8) or a mint (`03 00 0a
/// 00`: type 10), decoded with the `rl_primitives::asset_tx` payloads. A
/// payload that does not decode is `None`: the row reads as it did before
/// (never a panic on chain data). Every other tx type is `None`.
fn issue_kind(tx: &RawTx) -> Option<IssueKind> {
    match (tx.version, tx.tx_type) {
        (3, 8) => NewAssetTx::from_payload(&tx.extra_payload)
            .ok()
            .filter(|t| plausible_asset_name(&t.name))
            .map(|t| IssueKind::Created { name: t.name }),
        (3, 10) => MintAssetTx::from_payload(&tx.extra_payload)
            .ok()
            .map(|t| IssueKind::Minted {
                amount: tx
                    .outputs
                    .iter()
                    .filter_map(|o| Script::new(o.script.clone()).asset_transfer().ok())
                    .find(|a| a.asset_id == t.asset_id)
                    .map(|a| a.amount),
                asset_id: t.asset_id,
            }),
        _ => None,
    }
}

/// P6-X111: the reward tag of a coinbase (tx type 5) that pays this wallet —
/// the outputs `is_ours` says yes to (the vouts the wallet holds coins from;
/// asked only for a coinbase with a height, so every other row costs nothing)
/// are classified with [`classify_reward`] at the tx's height. No known nodes
/// in v1: an empty [`NodeSet`], so a `SmartnodeLikely` amount (at least the
/// 20 % share of the block subsidy there, under the miner's share) reads as a
/// smartnode reward and everything else as the miner's own output. `None`
/// for every other tx type, for a coinbase without a height (unconfirmed)
/// and when none of its outputs is ours. A label only — balance, maturity and
/// coin selection never read it.
fn reward_tag(
    params: &Params,
    tx: &RawTx,
    height: Option<u32>,
    is_ours: impl Fn(u32) -> bool,
) -> Option<RewardTag> {
    if tx.tx_type != u16::from(TxType::Coinbase.to_u8()) {
        return None;
    }
    let Some(height) = height else {
        return None; // no height, no subsidy to classify against
    };
    let nodes = NodeSet::default(); // v1: no known nodes
    let (mut mined, mut node) = (false, false);
    for (i, out) in tx.outputs.iter().enumerate() {
        let Ok(i) = u32::try_from(i) else {
            continue;
        };
        if !is_ours(i) {
            continue;
        }
        match classify_reward(params, &out.script, out.value, height, &nodes) {
            RewardKind::Mining => mined = true,
            // The certain arm is unreachable with an empty NodeSet; both
            // node arms tag the same way.
            RewardKind::Smartnode { .. } | RewardKind::SmartnodeLikely => node = true,
        }
    }
    match (mined, node) {
        (true, true) => Some(RewardTag::MinedAndNode),
        (true, false) => Some(RewardTag::Mined),
        (false, true) => Some(RewardTag::Node),
        (false, false) => None,
    }
}

/// Core's limits for a confirmed asset name. A transaction that no block holds
/// yet can carry any text, which must not reach a row title.
fn plausible_asset_name(name: &str) -> bool {
    (3..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b' '))
}

/// The special fee of an asset create/mint in satoshi (fee × COIN, the
/// whole-RTM `fee` field of the payload) — `None` for every other tx and
/// for a payload that does not decode (P6-AS8: `tx_detail` shows it on its
/// fee line as it already does for futures).
fn special_fee_sats(tx: &RawTx) -> Option<u64> {
    let fee = match (tx.version, tx.tx_type) {
        (3, 8) => NewAssetTx::from_payload(&tx.extra_payload).ok()?.fee,
        (3, 10) => MintAssetTx::from_payload(&tx.extra_payload).ok()?.fee,
        _ => return None,
    };
    Some(fee as u64 * crate::amount::COIN)
}

/// Asset ids involved in a tx: the coins it paid (their `utxos.asset_id`)
/// plus the transfer data of its own asset outputs. Lowercased, deduped.
/// Test-only: the batched [`history`] folds this into [`UtxoMaps`]; the
/// oracle still calls it per row (Fable 033, card P4F-16).
#[cfg(test)]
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
/// time, instant_locked) — decoded row by row so one corrupt body never
/// sinks the list.
type RawTxRow = (Vec<u8>, Option<Vec<u8>>, String, Option<i64>, i64, i64);

/// The detail page's single row: (raw body, height, time, instant_locked).
type TxDetailRow = (Option<Vec<u8>>, Option<i64>, i64, i64);

/// One keyset page of the transactions listing (P6-A2f): the cheap filters
/// — the inclusive `time` window (`from`/`to`), the futures keep-set, and
/// the cursor — run in SQL in `(time DESC, txid DESC)` order, at most
/// `count` rows. Bind order follows clause order.
fn fetch_history_page(
    conn: &Connection,
    q: &HistoryQuery,
    cursor: Option<(i64, Txid)>,
    count: usize,
) -> Result<Vec<RawTxRow>, CoreError> {
    let (sql, binds) = history_page_sql(q, cursor, count);
    let binds_refs: Vec<&dyn rusqlite::types::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
    let mut stmt = conn.prepare(&sql).map_err(db_err)?;
    stmt.query_map(&binds_refs[..], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })
    .map_err(db_err)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(db_err)
}

/// [`fetch_history_page`]'s statement and its values.
fn history_page_sql(
    q: &HistoryQuery,
    cursor: Option<(i64, Txid)>,
    count: usize,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(from) = q.from {
        clauses.push("time >= ?".into());
        binds.push(Box::new(from));
    }
    if let Some(to) = q.to {
        clauses.push("time <= ?".into());
        binds.push(Box::new(to));
    }
    if q.futures_only {
        // The Futures chip's keep-set (Fable 020 item 1) — the same rule
        // as [`future_lock_txids`], read inside the listing.
        clauses.push(format!(
            "txid IN (SELECT txid FROM utxos \
             WHERE (flags & {FLAG_FUTURE_LOCKED}) != 0 AND spent_by_txid IS NULL)"
        ));
    }
    if q.futures_history {
        // The Futures page's history (P6-X130): keep exactly the wallet's
        // transactions that ARE futures — transaction type 7. The version
        // field's upper 16 bits are the type and `raw` starts with the
        // version (little endian), so bytes 3-4 of `raw` are `x'0700'`.
        // A row without `raw` (a legacy NULL) is kept only when it is in
        // the `futures_only` keep-set above (mirrors the oracle).
        clauses.push(format!(
            "txid IN (SELECT txid FROM transactions WHERE substr(raw, 3, 2) = x'0700' \
             UNION ALL SELECT t.txid FROM utxos u CROSS JOIN transactions t ON t.txid = u.txid \
             WHERE (u.flags & {FLAG_FUTURE_LOCKED}) != 0 AND u.spent_by_txid IS NULL \
             AND t.raw IS NULL)"
        ));
    }
    match q.direction {
        // P6-X152: the rows a direction can keep, from the coins (the sign of
        // the net amount still decides): a receipt holds a coin of this
        // wallet; a payment spends one, and only a transaction no block holds
        // can name a coin that another one is recorded to spend.
        Some(Direction::Received) => {
            clauses.push("EXISTS (SELECT 1 FROM utxos u WHERE u.txid = transactions.txid)".into());
        }
        Some(Direction::Sent) => clauses.push(
            "(EXISTS (SELECT 1 FROM utxos u WHERE u.spent_by_txid = transactions.txid) \
             OR txid IN (SELECT txid FROM transactions WHERE status NOT IN ('Confirmed', 'Final')))"
                .into(),
        ),
        None => {}
    }
    if !q.kinds.rtm {
        // P6-X152: only futures or asset transactions are asked for. SQL
        // names the rows that can be one ([`tx_kind`] still decides), so a
        // wallet without any reads nothing.
        clauses.push(format!("txid IN ({})", kind_candidates(q.kinds)));
    }
    if let Some((c_time, c_txid)) = cursor {
        // Strictly after the cursor in the existing order (time DESC,
        // txid DESC) — exclusive, so a run of equal timestamps can't stall
        // paging the way the old inclusive `to = oldest` did. In parentheses
        // (P6-X48): the clauses are joined with a bare AND, and an unwrapped
        // OR let rows sharing the cursor's time escape every other filter.
        // P6-X152: `time <= ?` stands alone, so the page is one range of
        // `idx_transactions_time`. As one OR of two ranges SQLite collected
        // every older row, its whole body included, and sorted them — for
        // each page.
        clauses.push("time <= ? AND (time < ? OR txid < ?)".into());
        binds.push(Box::new(c_time));
        binds.push(Box::new(c_time));
        binds.push(Box::new(c_txid.as_bytes().to_vec()));
    }
    // P6-X152: the history index (time, txid) answers every clause above, so
    // the walk reads no row; only the page's own rows are read, by rowid.
    let mut walk = String::from("SELECT rowid FROM transactions INDEXED BY idx_transactions_time");
    if !clauses.is_empty() {
        walk.push_str(" WHERE ");
        walk.push_str(&clauses.join(" AND "));
    }
    walk.push_str(" ORDER BY time DESC, txid DESC");
    if count != usize::MAX {
        walk.push_str(" LIMIT ?");
        binds.push(Box::new(count as i64));
    }
    let sql = format!(
        "SELECT t.txid, t.raw, t.status, t.height, t.time, t.instant_locked \
         FROM ({walk}) w CROSS JOIN transactions t ON t.rowid = w.rowid \
         ORDER BY t.time DESC, t.txid DESC"
    );
    (sql, binds)
}

/// Transaction history rows matching `q` (api.rs row 526), newest first.
///
/// Fable 033 — one SQL query per call: three fixed reads regardless of
/// row count (the labels, the transactions listing, and one `utxos` scan
/// into [`UtxoMaps`]). The per-row lookups the oracle ran — one `status`
/// SELECT, one `SUM`, one per-input SELECT, one `DISTINCT asset_id` —
/// become in-memory joins; the status comes straight off the row the
/// listing already returned.
///
/// P6-A2f (fable-findings 022 item 1) — the cheap filters run *inside*
/// [`fetch_history_page`]: the inclusive `time` window (`from`/`to`) and
/// the futures keep-set, with the same `ORDER BY time DESC, txid DESC`.
/// Rows are pulled in keyset pages sized to the row budget, so page 2 of
/// a 5,000-row wallet decodes ~200 txs instead of 5,000. The expensive
/// filters — label (a decoded output address), direction (the net sign),
/// asset (the decoded asset legs) — can only test a decoded row, so they
/// stay in the loop; a dropped row does not count against the budget, and
/// the cursor advances until the page comes back short.
pub(crate) fn history(rt: &CoreRuntime, q: &HistoryQuery) -> Result<Vec<TxSummary>, CoreError> {
    history_rows(rt, q, false)
}

/// P6-X23: every wallet tx with a time in `from..=to`, newest first,
/// whatever it moved — the base RTM view and every asset's view in one
/// read ([`crate::api::Core::history_all`], the CSV export's).
pub(crate) fn history_every_view(
    rt: &CoreRuntime,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<TxSummary>, CoreError> {
    let q = HistoryQuery {
        from,
        to,
        ..HistoryQuery::default()
    };
    history_rows(rt, &q, true)
}

/// P6-X144: the wallet's `limit` newest transactions of kind `TxKind::Asset`
/// (newest first, whether they moved RTM or not — `every_view`) with each
/// one's full detail: the Assets page's "Recent activity" section
/// ([`crate::api::Core::recent_assets`]). No wallet (or no asset transactions)
/// = an empty list.
pub(crate) fn recent_assets(rt: &CoreRuntime, limit: u32) -> Result<Vec<TxDetail>, CoreError> {
    let q = HistoryQuery {
        kinds: TxKinds {
            rtm: false,
            futures: false,
            assets: true,
        },
        limit: Some(limit),
        ..HistoryQuery::default()
    };
    let rows = history_rows(rt, &q, true)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        // The row was read from this ledger moments ago: a missing detail is
        // torn data, so it is a typed error, not a panic (rule 5).
        let Some(detail) = tx_detail(rt, row.txid)? else {
            return Err(CoreError::Other(format!(
                "recent asset row is missing from the ledger ({})",
                row.txid.to_display_hex()
            )));
        };
        out.push(detail);
    }
    Ok(out)
}

/// [`history`]'s rows; `every_view` keeps a row whatever its asset legs
/// (the asset filter and the base view's RTM-neutral cut are skipped).
fn history_rows(
    rt: &CoreRuntime,
    q: &HistoryQuery,
    every_view: bool,
) -> Result<Vec<TxSummary>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let conn = db.conn();
    let labels = load_labels(conn)?.by_hash(&rt.params);

    // The per-coin facts the oracle fetched row by row — one `utxos`
    // scan, cached process-wide by the ledger's change counter (P6-A2f).
    let utxo_maps = utxo_maps_cached(db)?;

    let limit = q.limit.map(|l| l as usize).unwrap_or(usize::MAX);
    let mut cursor: Option<(i64, Txid)> = q.before;
    let mut out: Vec<TxSummary> = Vec::with_capacity(limit.min(200));
    // Keyset pages of `remaining` rows: the cheap filters (the `time`
    // window, the futures keep-set) run in SQL (P6-A2f). Rows a decoded
    // filter drops do not count against the row budget — the base RTM view
    // hides RTM-neutral asset txs even with no asset filter — so the
    // cursor walks forward page by page until a page comes back short.
    while out.len() < limit {
        let remaining = limit - out.len();
        let rows = fetch_history_page(conn, q, cursor, remaining)?;
        let short = rows.len() < remaining;
        for (txid_bytes, raw, status_text, height, time, instant_locked) in &rows {
            let txid = txid_from_bytes(txid_bytes)?;
            // Status straight off the row; a corrupt value fails exactly the
            // way the oracle's per-row lookup did.
            let status = match LedgerStatus::parse(status_text) {
                Some(s) => s,
                None => {
                    return Err(map_ledger(LedgerError::Corrupt(format!(
                        "transactions.status {status_text:?}"
                    ))));
                }
            };
            let raw_tx = decode_raw(raw, &txid)?;
            let received = utxo_maps.received.get(txid_bytes).copied().unwrap_or(0);
            let spent = raw_tx
                .as_ref()
                .map(|tx| {
                    tx.inputs.iter().fold(0u64, |sum, inp| {
                        sum.saturating_add(
                            utxo_maps
                                .coins
                                .get(&(inp.prev_out.txid.as_bytes().to_vec(), inp.prev_out.vout))
                                .copied()
                                .map(|a| a as u64)
                                .unwrap_or(0),
                        )
                    })
                })
                .unwrap_or(0);
            let label = raw_tx
                .as_ref()
                .and_then(|t| first_labeled_output(t, &rt.params, &labels));
            let mut assets: Vec<String> = utxo_maps
                .paid_assets
                .get(txid_bytes)
                .cloned()
                .unwrap_or_default();
            if let Some(tx) = &raw_tx {
                for out in &tx.outputs {
                    let s = Script::new(out.script.clone());
                    if s.is_asset_script()
                        && let Ok(t) = s.asset_transfer()
                    {
                        let l = t.asset_id.to_ascii_lowercase();
                        if !assets.contains(&l) {
                            assets.push(l);
                        }
                    }
                }
            }

            let net = received as i64 - spent as i64;

            // Label search (Fable 020 item 2): case-insensitive substring —
            // typing "ali" finds a row labelled "Alice".
            if let Some(want) = &q.label {
                let needle = want.to_ascii_lowercase();
                let hit = matches!(&label, Some(l) if l.to_ascii_lowercase().contains(&needle));
                if !hit {
                    continue;
                }
            }
            // Direction (Fable 020 item 1): the sign of `net_sats`, the GUI's
            // Received/Sent rule — applied here so a tab reaches rows beyond the
            // pages already loaded.
            if let Some(dir) = q.direction {
                match dir {
                    Direction::Received if net <= 0 => continue,
                    Direction::Sent if net >= 0 => continue,
                    _ => {}
                }
            }
            // P6-X142: the kinds the Activity switches keep.
            let kind = tx_kind(raw_tx.as_ref());
            if !q.kinds.has(kind) {
                continue;
            }
            let involves = |want: &str| assets.iter().any(|a| a == &want.to_ascii_lowercase());
            match &q.asset_id {
                _ if every_view => {}
                Some(want) if involves(want) => {}
                // Base RTM view: every tx that moves RTM — entries without an
                // asset id, plus asset txs whose RTM legs move value (the RTM
                // fee an asset send pays and the RTM change it returns).
                None if assets.is_empty() || received != spent => {}
                _ => continue,
            }
            let consolidation = match &raw_tx {
                Some(tx) => consolidation_shape(tx, txid_bytes, |t, v| {
                    Ok(utxo_maps.coins.contains_key(&(t.to_vec(), v)))
                })?,
                None => false,
            };
            // P6-AS8: the issue kind (asset create / mint), from the raw bytes.
            let issue = raw_tx.as_ref().and_then(issue_kind);
            // P6-X111: the reward tag (a coinbase paying this wallet), from
            // the same raw bytes and the cached coins.
            let reward = raw_tx.as_ref().and_then(|tx| {
                reward_tag(&rt.params, tx, height.map(|h| h as u32), |v| {
                    utxo_maps.coins.contains_key(&(txid_bytes.clone(), v))
                })
            });

            out.push(TxSummary {
                txid,
                height: height.map(|h| h as u32),
                timestamp: *time,
                status: map_status(status),
                net_sats: net,
                label,
                instant_locked: *instant_locked != 0,
                consolidation,
                issue,
                reward,
                kind,
            });
        }
        if short {
            break;
        }
        if let Some(last) = rows.last() {
            // A full page: continue strictly after its last row.
            cursor = Some((last.4, txid_from_bytes(&last.0)?));
        } else {
            break;
        }
    }
    Ok(out)
}

/// The pre-Fable-033 [`history`] — one round trip per row per look-up —
/// kept test-only so the batched rewrite stays comparable on a generated
/// ledger (card P4F-16). Never called from production paths.
#[cfg(test)]
pub(crate) fn history_oracle(
    rt: &CoreRuntime,
    q: &HistoryQuery,
) -> Result<Vec<TxSummary>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    let labels = load_labels(conn)?;

    let mut stmt = conn
        .prepare(
            "SELECT txid, raw, status, height, time, instant_locked FROM transactions \
             ORDER BY time DESC, txid DESC",
        )
        .map_err(db_err)?;
    let rows: Vec<RawTxRow> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;

    // The Futures chip's keep-set (Fable 020 item 1) — one scan only when
    // the query actually asks for it (mirrors the batched path so the
    // comparison stays a valid cross-check of every filter). Also read for
    // P6-X130's history filter, which needs it to keep a legacy NULL-`raw`
    // row only when its txid is in that set.
    let future_txids: HashSet<Vec<u8>> = if q.futures_only || q.futures_history {
        future_lock_txids(conn)?
    } else {
        HashSet::new()
    };

    let limit = q.limit.map(|l| l as usize).unwrap_or(usize::MAX);
    let mut out: Vec<TxSummary> = Vec::with_capacity(rows.len().min(limit));
    for (txid_bytes, raw, _status_text, height, time, instant_locked) in &rows {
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

        let net = received as i64 - spent as i64;

        // Keyset cursor (Fable 020 item 3): keep only rows strictly after the
        // cursor in the existing order (time DESC, txid DESC). Exclusive, so a
        // run of equal timestamps can't stall paging the way the old inclusive
        // `to = oldest` did.
        if let Some((c_time, c_txid)) = q.before {
            if *time > c_time {
                continue;
            }
            if *time == c_time && txid.as_bytes() >= c_txid.as_bytes() {
                continue;
            }
        }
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
        // Label search (Fable 020 item 2): case-insensitive substring —
        // typing "ali" finds a row labelled "Alice".
        if let Some(want) = &q.label {
            let needle = want.to_ascii_lowercase();
            let hit = matches!(&label, Some(l) if l.to_ascii_lowercase().contains(&needle));
            if !hit {
                continue;
            }
        }
        // Direction (Fable 020 item 1): the sign of `net_sats`, the GUI's
        // Received/Sent rule — applied here so a tab reaches rows beyond the
        // pages already loaded.
        if let Some(dir) = q.direction {
            match dir {
                Direction::Received if net <= 0 => continue,
                Direction::Sent if net >= 0 => continue,
                _ => {}
            }
        }
        // P6-X142: the kinds the Activity switches keep.
        let kind = tx_kind(raw_tx.as_ref());
        if !q.kinds.has(kind) {
            continue;
        }
        // Futures chip (Fable 020 item 1): keep only future-lock txids.
        if q.futures_only && !future_txids.contains(txid_bytes) {
            continue;
        }
        // The Futures page's history (P6-X130): keep exactly the wallet's
        // transactions that ARE futures — the same rule as the batched
        // path, tested on the decoded row: transaction type 7 (the
        // version field's upper 16 bits). A row without `raw` (a legacy
        // NULL) is kept only when it is in the `futures_only` keep-set —
        // a decoded row cannot prove the type, and the batched path keeps
        // exactly that set for such rows.
        if q.futures_history {
            let is_future = raw_tx
                .as_ref()
                .is_some_and(|tx| tx.tx_type == TX_TYPE_FUTURE);
            let legacy_in_keep_set = raw.is_none() && future_txids.contains(txid_bytes);
            if !is_future && !legacy_in_keep_set {
                continue;
            }
        }
        let involves = |want: &str| assets.iter().any(|a| a == &want.to_ascii_lowercase());
        match &q.asset_id {
            Some(want) if involves(want) => {}
            // Base RTM view: every tx that moves RTM — entries without an
            // asset id, plus asset txs whose RTM legs move value (the RTM
            // fee an asset send pays and the RTM change it returns).
            None if assets.is_empty() || received != spent => {}
            _ => continue,
        }
        let consolidation = match &raw_tx {
            Some(tx) => consolidation_shape(tx, txid_bytes, |t, v| is_tracked_coin(conn, t, v))?,
            None => false,
        };
        // P6-AS8: the issue kind (asset create / mint), from the raw bytes.
        let issue = raw_tx.as_ref().and_then(issue_kind);
        // P6-X111: the reward tag (a coinbase paying this wallet), from the
        // same raw bytes (the oracle's per-row lookups).
        let reward = raw_tx.as_ref().and_then(|tx| {
            reward_tag(&rt.params, tx, height.map(|h| h as u32), |v| {
                matches!(is_tracked_coin(conn, txid_bytes, v), Ok(true))
            })
        });

        out.push(TxSummary {
            txid,
            height: height.map(|h| h as u32),
            timestamp: *time,
            status: map_status(status),
            net_sats: net,
            label,
            instant_locked: *instant_locked != 0,
            consolidation,
            issue,
            reward,
            kind,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// The per-coin facts [`history`] joins in memory — one scan of `utxos`
/// instead of the oracle's per-row queries: the received value per
/// producing tx (the `COALESCE(SUM(amount_sat), 0)`), the amount of every
/// coin (what a spend pays back), and the paid asset ids per producing tx
/// (lowercased, deduped — the base-RTM/asset view only ever tests
/// membership, and the order never escapes the function).
struct UtxoMaps {
    /// Sum of `amount_sat` per producing txid bytes.
    received: HashMap<Vec<u8>, u64>,
    /// Amount of every tracked coin, keyed (txid bytes, vout).
    coins: HashMap<(Vec<u8>, u32), i64>,
    /// Lowercased distinct asset ids a producing tx's coins carry.
    paid_assets: HashMap<Vec<u8>, Vec<String>>,
}

fn load_utxo_maps(conn: &Connection) -> Result<UtxoMaps, CoreError> {
    let mut maps = UtxoMaps {
        received: HashMap::new(),
        coins: HashMap::new(),
        paid_assets: HashMap::new(),
    };
    let mut stmt = conn
        .prepare("SELECT txid, vout, amount_sat, asset_id FROM utxos")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (txid, vout, amt, asset) = row.map_err(db_err)?;
        *maps.received.entry(txid.clone()).or_insert(0) += amt as u64;
        maps.coins.insert((txid.clone(), vout), amt);
        if let Some(a) = asset {
            let lower = a.to_ascii_lowercase();
            let vec = maps.paid_assets.entry(txid).or_default();
            if !vec.contains(&lower) {
                vec.push(lower);
            }
        }
    }
    Ok(maps)
}

/// Process-wide [`UtxoMaps`] cache (P6-A2f, fable-findings 022 item 1):
/// one entry keyed by (wallet path, ledger change counter). The ledger
/// bumps the counter inside the very transaction of every committed
/// mutation (apply, `note_header_times`, freeze/unfreeze), so a counter
/// read on a fresh statement matches iff the committed rows are
/// unchanged — and the WAL snapshot that statement then sees is exactly
/// the state the maps were built from. The label map stays per call:
/// `address_book` is tiny, and its writers (the runtime's label API) do
/// not bump the ledger counter.
struct UtxoMapsCacheEntry {
    path: PathBuf,
    counter: u64,
    maps: Arc<UtxoMaps>,
}

static UTXO_MAPS_CACHE: Mutex<Option<UtxoMapsCacheEntry>> = Mutex::new(None);

/// P6-G07: empty the process-wide cache for the next test (called from
/// `crate::core::test_guard`).
#[cfg(test)]
pub(crate) fn test_reset() {
    *UTXO_MAPS_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

#[cfg(test)]
static UTXO_MAPS_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static UTXO_MAPS_MISSES: AtomicU64 = AtomicU64::new(0);

/// Read (or rebuild) the utxo maps for `db` from the cache above.
fn utxo_maps_cached(db: &rl_store::WalletDb) -> Result<Arc<UtxoMaps>, CoreError> {
    let path = db.path().to_path_buf();
    let counter = change_counter(db.conn()).map_err(map_ledger)?;
    let mut cache = UTXO_MAPS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = cache.as_ref()
        && entry.path == path
        && entry.counter == counter
    {
        #[cfg(test)]
        UTXO_MAPS_HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(Arc::clone(&entry.maps));
    }
    #[cfg(test)]
    UTXO_MAPS_MISSES.fetch_add(1, Ordering::Relaxed);
    let maps = Arc::new(load_utxo_maps(db.conn())?);
    *cache = Some(UtxoMapsCacheEntry {
        path,
        counter,
        maps: Arc::clone(&maps),
    });
    Ok(maps)
}

#[cfg(test)]
/// The cache hit/miss counts, reset to zero (test isolation: the cache is
/// process-wide and other tests' wallets share the one entry slot).
fn utxo_maps_cache_stats_reset() -> (u64, u64) {
    (
        UTXO_MAPS_HITS.swap(0, Ordering::Relaxed),
        UTXO_MAPS_MISSES.swap(0, Ordering::Relaxed),
    )
}

/// The txids the Futures chip keeps (Fable 020 item 1): a txid with an
/// unspent future-locked utxo — the SAME rule [`futures`] applies, read
/// straight off the `utxos` column (`flags & FLAG_FUTURE_LOCKED`,
/// `spent_by_txid IS NULL`) so `history` need not re-open the ledger.
/// Test-only since P6-A2f: the batched [`history`] pushes this rule into
/// its listing query; the oracle keeps the set form.
#[cfg(test)]
fn future_lock_txids(conn: &Connection) -> Result<HashSet<Vec<u8>>, CoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT txid FROM utxos \
             WHERE (flags & ?1) != 0 AND spent_by_txid IS NULL",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![FLAG_FUTURE_LOCKED], |r| r.get::<_, Vec<u8>>(0))
        .map_err(db_err)?;
    rows.collect::<Result<HashSet<_>, _>>().map_err(db_err)
}

// ---------------------------------------------------------------------------
// 531 — tx_detail

/// Full detail for `txid` (api.rs row 531); `Ok(None)` when the ledger
/// never saw the tx.
///
/// Fee math from known inputs: `miner_fee_sats` is `sum(inputs) −
/// sum(outputs)` when every input's value is known to the ledger, else
/// `None`. An unknown input shows an empty script and no value.
/// `special_fee_sats` is the asset create/mint special fee (fee × COIN,
/// P6-AS8) — `None` for every other tx (futures keep their own shape).
pub(crate) fn tx_detail(rt: &CoreRuntime, txid: Txid) -> Result<Option<TxDetail>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    let bytes = txid.as_bytes().to_vec();

    let row: Option<TxDetailRow> = conn
        .query_row(
            "SELECT raw, height, time, instant_locked FROM transactions WHERE txid = ?1",
            params![bytes],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((raw, height, time, instant_locked)) = row else {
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
        let coin: Option<(i64, String)> = cached_row(
            conn,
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
                let script = prev_script(conn, prev, addr_enum.as_ref())?;
                // P6-X23: the asset an asset coin of ours carried, read from
                // the coin's own script as an output's is (spec 06) — the
                // wallet's asset net needs both sides.
                let s = Script::new(script.clone());
                let asset = if s.is_asset_script() {
                    s.asset_transfer().ok()
                } else {
                    None
                };
                inputs.push(ScriptView {
                    script,
                    address: addr_enum,
                    value_sats: Some(amt as u64),
                    is_ours: true, // the coin is tracked — it pays a known address
                    asset,
                });
            }
            None => {
                all_inputs_known = false;
                // P6-M9: a foreign input carries its own `scriptSig` (the
                // api doc's input script); a standard P2PKH spend also
                // names its address. Its value stays unknown (no previous
                // output in a light wallet).
                inputs.push(ScriptView {
                    script: inp.script_sig.clone(),
                    address: p2pkh_spender(&inp.script_sig),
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

    let consolidation = consolidation_shape(&raw_tx, &bytes, |t, v| is_tracked_coin(conn, t, v))?;
    // P6-X111: the reward tag (a coinbase paying this wallet), from the same
    // raw bytes (one lookup per output of a coinbase).
    let reward = reward_tag(&rt.params, &raw_tx, height.map(|h| h as u32), |v| {
        matches!(is_tracked_coin(conn, &bytes, v), Ok(true))
    });
    // P6-AS8: the issue kind + the special fee (fee × COIN), from the raw bytes.
    let summary = TxSummary {
        txid,
        height: height.map(|h| h as u32),
        timestamp: time,
        status: map_status(status),
        net_sats: received as i64 - spent as i64,
        label,
        instant_locked: instant_locked != 0,
        consolidation,
        issue: issue_kind(&raw_tx),
        reward,
        kind: tx_kind(Some(&raw_tx)),
    };
    // The special fee is paid out of the inputs too: it is not a miner fee.
    let special_fee = special_fee_sats(&raw_tx).filter(|_| all_inputs_known);
    let miner_fee_sats = all_inputs_known.then(|| {
        sum_in
            .saturating_sub(sum_out)
            .saturating_sub(special_fee.unwrap_or(0))
    });
    Ok(Some(TxDetail {
        summary,
        inputs,
        outputs,
        miner_fee_sats,
        special_fee_sats: special_fee,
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
    let raw: Option<Vec<u8>> = cached_row(
        conn,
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
// 541 — futures (incoming: the ledger's FutureLocked coins; outgoing: the
// futures this wallet sent for other people — P6-FUT-1)

/// Future locks with countdown state (api.rs row 541, §6.7). Two sources,
/// one list:
///
/// **Incoming** (v0, unchanged) — the ledger's unspent
/// `FLAG_FUTURE_LOCKED` coins: the triggers decode from each coin's
/// creating future tx (`-1` disables a trigger → `None`), while
/// `spendable` and the countdown's time input come straight from
/// [`Ledger::future_lock`] — the ONE rule the balances and coin selection
/// run (Core `validateFutureCoin`, spec 05 §3.5, P4-B1-F3). The old copy of
/// the rule here used the pre-F1 `tip − h ≥ m` block trigger and the wall
/// clock, so `future list` said "locked" one block after `send` could
/// already spend the coin; no copy of the rule remains in rl-core. An
/// unknown payload stays locked (conservative: Locked is the safe side).
///
/// **Outgoing** (P6-FUT-1 contract change) — the futures this wallet SENT
/// for other people: tracked txs whose payload is a type-7 future and
/// whose designated lock output pays an address we do not own. Derived
/// from the ledger (no new storage: a restore that saw the tx re-books
/// its input utxos, so the derivation survives), gated on the tx spending
/// at least one tracked utxo (our own send — a third party's future seen
/// in relay is not ours to list). One `Outgoing` row per such tx: the
/// lock output's amount, `recipient` the payee, `spendable` always
/// `false` (not our coin). A future sent to OUR OWN address is a lock
/// output paying a derived/imported address — it stays a single
/// `Incoming` row (the utxo path), never an outgoing one.
pub(crate) fn futures(rt: &CoreRuntime) -> Result<Vec<FutureLock>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = open_ledger(rt)?;
    let conn = db.conn();
    // P6-X152: the future-locked coins alone (an index names them).
    let views = ledger.future_locked_utxos().map_err(map_ledger)?;

    let mut out = Vec::new();
    for v in views {
        let t = future_triggers(conn, &v.txid)?;
        // Same rule, same inputs as the ledger's balances and coin
        // selection (P4-B1-F3 decision 1): `future_lock` ran
        // `future_mature` with the recorded header time when known, else
        // the stored time, against `effective_now`.
        let state = ledger.future_lock(&v).map_err(map_ledger)?;
        out.push(FutureLock {
            txid: v.txid,
            amount_sats: v.amount_sat,
            maturity: t.maturity,
            lock_time: t.lock_time,
            confirmed_height: v.height.map(|h| h as u32),
            confirmed_time: state.confirmed_time,
            spendable: state.spendable,
            direction: FutureDirection::Incoming,
            recipient: None,
        });
    }
    outgoing_futures(conn, &rt.params, &mut out)?;
    out.sort_by(|a, b| a.txid.as_bytes().cmp(b.txid.as_bytes()));
    Ok(out)
}

/// The outgoing half of [`futures`] (P6-FUT-1): every tracked tx that is a
/// future WE sent — a non-dead row (not `Conflicted`/`Dropped`; a corrupt
/// status or raw body is skipped, an undecodable row locks nothing)
/// decoding to a type-7 future whose designated lock output
/// (`FutureTx::lock_output_index`) is a P2PKH/P2SH paying an address we do
/// not own, with at least one input spending a utxo this wallet tracks.
/// Appends one `Outgoing` row per such tx.
fn outgoing_futures(
    conn: &Connection,
    params: &rl_primitives::network::Params,
    out: &mut Vec<FutureLock>,
) -> Result<(), CoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT txid, raw, status, height, time FROM transactions \
             WHERE substr(raw, 3, 2) = x'0700' ORDER BY rowid",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (txid_b, raw, status, height, time) = row.map_err(db_err)?;
        let Some(status) = LedgerStatus::parse(&status) else {
            continue;
        };
        if matches!(status, LedgerStatus::Conflicted | LedgerStatus::Dropped) {
            continue;
        }
        let Some(raw) = raw else {
            continue;
        };
        let Ok(tx) = RawTx::decode(&mut Decoder::new(&raw)) else {
            continue;
        };
        if tx.tx_type != TX_TYPE_FUTURE {
            continue;
        }
        let Ok(payload) = FutureTx::decode(&mut Decoder::new(&tx.extra_payload)) else {
            continue;
        };
        let Some(lock_out) = tx.outputs.get(payload.lock_output_index as usize) else {
            continue;
        };
        let Some(addr) = script_addr_enum(&lock_out.script) else {
            continue;
        };
        let recipient = addr.display(params);
        if is_known_address(conn, &recipient)? {
            // Self-future: the lock pays one of our own addresses (derived
            // or imported — both persist to the `addresses` table). The
            // Incoming utxo row already lists the coin; no outgoing row.
            continue;
        }
        if !spends_tracked_utxo(conn, &tx)? {
            // Not our send: a third party's future seen in relay does not
            // list for us.
            continue;
        }
        let txid = txid_from_bytes(&txid_b)?;
        out.push(FutureLock {
            txid,
            amount_sats: lock_out.value,
            maturity: (payload.maturity >= 0).then_some(payload.maturity),
            lock_time: (payload.lock_time >= 0).then_some(payload.lock_time),
            confirmed_height: height.map(|h| h as u32),
            confirmed_time: Some(time),
            spendable: false,
            direction: FutureDirection::Outgoing,
            recipient: Some(recipient),
        });
    }
    Ok(())
}

/// Whether at least one of `tx`'s inputs spends a utxo this wallet tracks
/// (the "our own send" gate for outgoing futures): a spent coin's row stays
/// in the `utxos` table, so the membership test holds after confirmation
/// and after a restore that re-booked the inputs.
fn spends_tracked_utxo(conn: &Connection, tx: &RawTx) -> Result<bool, CoreError> {
    for inp in &tx.inputs {
        let exists: bool = cached_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM utxos WHERE txid = ?1 AND vout = ?2)",
            params![
                inp.prev_out.txid.as_bytes().to_vec(),
                inp.prev_out.vout as i64
            ],
            |r| r.get(0),
        )
        .map_err(db_err)?;
        if exists {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Decoded future triggers for one coin: `None` means "trigger disabled"
/// (`-1` or nothing decoded — a coin whose payload can't be read shows no
/// triggers; its spendable state comes from [`Ledger::future_lock`], which
/// keeps such coins locked, conservative).
#[derive(Debug)]
struct FutureTriggers {
    maturity: Option<i32>,
    lock_time: Option<i32>,
}

impl FutureTriggers {
    /// Nothing decoded: the coin counts as locked.
    const DISABLED: Self = Self {
        maturity: None,
        lock_time: None,
    };
}

/// `(maturity, lock_time)` for a coin's creating tx.
fn future_triggers(conn: &Connection, txid: &Txid) -> Result<FutureTriggers, CoreError> {
    let raw: Option<Vec<u8>> = cached_row(
        conn,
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
        }),
        Err(_) => Ok(FutureTriggers::DISABLED),
    }
}

// ---------------------------------------------------------------------------
// 574 — set_settings

/// Persist wallet settings (api.rs row 574). The fee rate lands on
/// [`FEE_RATE_KEY`] — `None` clears it (an empty value is read back as
/// "no setting" by `draft_send`'s `settings_fee`, so the MINIMUM preset
/// applies again); the `paranoid` flag lands on [`PARANOID_KEY`] (read by
/// the PoW policy, P3-A). The outbound-service settings (P4-B4-1 contract
/// change) land on the five `settings/services/*` keys — one per
/// `ServicesSettings` field, always written (no clearing concept: the
/// wallet always has a complete `ServicesSettings`).
pub(crate) fn set_settings(rt: &mut CoreRuntime, s: &Settings) -> Result<(), CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    // P6-F005 (finding 005): the stored rate obeys the same rule as every
    // draft — 0 is below the min relay, above 1,000 sat/vB is above the
    // ceiling — validated BEFORE anything is written, so a bad value can
    // never tax a later send (the GUI form already caps at 1,000).
    crate::send::fee_rate_from_sats_per_vb(s.fee_rate_sats_per_vb)?;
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

// Base units per whole RTM coin (Core `COIN`, from `rl_core::amount`); a
// unique asset's `nAmount` counts ids as `nAmount / COIN` (spec 06 unique-ID
// ranges).
use crate::amount::COIN_I64 as COIN;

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

/// The `transactions` row shape behind [`summaries_for`] (clippy keeps the
/// tuple out of the signature, cf. [`RawTxRow`]): txid, raw, height, time,
/// instant_locked, status.
type TxSummaryRow = (Vec<u8>, Option<Vec<u8>>, Option<i64>, i64, i64, String);

/// [`summaries_for`]' row read: the listed txids' `transactions` rows (a
/// primary-key search per id).
const SUMMARY_TX_SQL: &str = "SELECT txid, raw, height, time, instant_locked, status \
     FROM transactions WHERE txid IN (SELECT unhex(value) FROM json_each(?1))";
/// [`summaries_for`]' coin read: every tracked coin (spent ones included)
/// of the listed txids — the ones they pay us and the ones their inputs
/// spend.
const SUMMARY_COINS_SQL: &str = "SELECT txid, vout, amount_sat FROM utxos \
     WHERE txid IN (SELECT unhex(value) FROM json_each(?1))";

#[cfg(test)]
thread_local! {
    /// P6-V41c test probe: SQL statements the summary read issued on this
    /// thread.
    static SUMMARY_STMTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts one summary-read statement for the P6-V41c query-count test.
fn count_summary_stmt() {
    #[cfg(test)]
    SUMMARY_STMTS.with(|c| c.set(c.get() + 1));
}

pub(crate) fn vanished(txid: &Txid) -> CoreError {
    CoreError::Other(format!(
        "tx vanished between apply and summary read: {txid}"
    ))
}

/// The full [`TxSummary`] for a known txid, read from the ledger: the
/// `Event::TxChanged` payload. Callers run it *after* the ledger apply so
/// the fields reflect the new state (a rolled-back tx comes back with
/// `height: None` and `Unconfirmed`). One id of [`summaries_for`].
pub(crate) fn summary_for(ledger: &Ledger, txid: &Txid) -> Result<TxSummary, CoreError> {
    summaries_for(ledger, std::slice::from_ref(txid))?
        .pop()
        .flatten()
        .unwrap_or_else(|| Err(vanished(txid)))
}

/// The [`TxSummary`] of each listed txid (P6-V41c, finding 069 item 4) in
/// three statements however many ids there are — the address book once,
/// the listed `transactions` rows in one `IN` list, and the coins those txs
/// pay us or spend in one more — where the per-id read ran four plus one per
/// input for each id. One slot per listed id, in order: `None` when the id
/// has no row (never created, or gone since the apply), else its summary or
/// its own corrupt-status / undecodable-raw error, as the per-id read gave.
pub(crate) fn summaries_for(
    ledger: &Ledger,
    txids: &[Txid],
) -> Result<Vec<Option<Result<TxSummary, CoreError>>>, CoreError> {
    if txids.is_empty() {
        return Ok(Vec::new());
    }
    let conn = ledger.db().conn();
    let labels = load_labels(conn)?;
    count_summary_stmt();
    let list = blob_list_json(txids.iter().map(|t| t.as_bytes().as_slice()));
    let rows: HashMap<Vec<u8>, TxSummaryRow> = conn
        .prepare_cached(SUMMARY_TX_SQL)
        .map_err(db_err)?
        .query_map(params![list], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(db_err)?
        .map(|row| row.map(|row: TxSummaryRow| (row.0.clone(), row)))
        .collect::<Result<_, _>>()
        .map_err(db_err)?;
    count_summary_stmt();
    // Decode each row once; collect the txids whose coins the amounts need
    // (the listed txs' own outputs plus every input's previous tx).
    let decoded: HashMap<&[u8], Result<Option<RawTx>, CoreError>> = txids
        .iter()
        .filter_map(|id| {
            let row = rows.get(id.as_bytes().as_slice())?;
            Some((row.0.as_slice(), decode_raw(&row.1, id)))
        })
        .collect();
    let mut coin_txids: BTreeSet<&[u8]> = decoded.keys().copied().collect();
    for tx in decoded
        .values()
        .filter_map(|d| d.as_ref().ok().and_then(Option::as_ref))
    {
        coin_txids.extend(
            tx.inputs
                .iter()
                .map(|i| i.prev_out.txid.as_bytes().as_slice()),
        );
    }
    let mut coins: HashMap<(Vec<u8>, i64), i64> = HashMap::new();
    let mut received: HashMap<Vec<u8>, i64> = HashMap::new();
    if !coin_txids.is_empty() {
        let mut stmt = conn.prepare_cached(SUMMARY_COINS_SQL).map_err(db_err)?;
        let found = stmt
            .query_map(params![blob_list_json(coin_txids)], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(db_err)?;
        for coin in found {
            let (txid, vout, amount) = coin.map_err(db_err)?;
            let sum = received.entry(txid.clone()).or_insert(0);
            *sum = sum.saturating_add(amount);
            coins.insert((txid, vout), amount);
        }
        count_summary_stmt();
    }
    let params = ledger.params();
    // One slot's summary, checks in the per-id read's order: the status
    // string, then the raw body, then the amounts and label.
    let summarize = |txid: &Txid, row: &TxSummaryRow| -> Result<TxSummary, CoreError> {
        let (txid_bytes, raw, height, time, instant_locked, status) = row;
        let status = LedgerStatus::parse(status).ok_or_else(|| {
            map_ledger(LedgerError::Corrupt(format!(
                "transactions.status {status:?}"
            )))
        })?;
        let raw_tx = match decoded.get(txid_bytes.as_slice()) {
            Some(Ok(tx)) => tx.as_ref(),
            // The decode error, built afresh for this slot (a listed id may
            // repeat; the error is not `Clone`).
            _ => return decode_raw(raw, txid).and(Err(vanished(txid))),
        };
        // `(received, spent)` as the per-id `amounts_for` gave it: received
        // = the coins this tx pays us, spent = the value of the tracked
        // coins its inputs consume.
        let received = received.get(txid_bytes).copied().unwrap_or(0) as u64;
        let spent = raw_tx.map_or(0u64, |tx| {
            tx.inputs.iter().fold(0u64, |acc, inp| {
                let key = (
                    inp.prev_out.txid.as_bytes().to_vec(),
                    inp.prev_out.vout as i64,
                );
                coins
                    .get(&key)
                    .map_or(acc, |a| acc.saturating_add(*a as u64))
            })
        });
        let label = raw_tx.and_then(|t| first_labeled_output(t, &params, &labels));
        // P6-AS8: the issue kind (asset create / mint), from the raw bytes.
        let issue = raw_tx.and_then(issue_kind);
        // The coins read above cover this tx's own outputs and every
        // input's previous tx, so the shape needs no further statement.
        let consolidation = match raw_tx {
            Some(tx) => consolidation_shape(tx, txid_bytes, |t, v| {
                Ok(coins.contains_key(&(t.to_vec(), i64::from(v))))
            })?,
            None => false,
        };
        // P6-X111: the reward tag (a coinbase paying this wallet), from the
        // same raw bytes and the same coins read.
        let reward = raw_tx.and_then(|tx| {
            reward_tag(&params, tx, height.map(|h| h as u32), |v| {
                coins.contains_key(&(txid_bytes.to_vec(), i64::from(v)))
            })
        });
        Ok(TxSummary {
            txid: *txid,
            height: height.map(|h| h as u32),
            timestamp: *time,
            status: map_status(status),
            net_sats: received as i64 - spent as i64,
            label,
            instant_locked: *instant_locked != 0,
            consolidation,
            issue,
            reward,
            kind: tx_kind(raw_tx),
        })
    };
    Ok(txids
        .iter()
        .map(|txid| {
            rows.get(txid.as_bytes().as_slice())
                .map(|row| summarize(txid, row))
        })
        .collect())
}

/// The `transactions` row shape behind [`summary_for_oracle`].
#[cfg(test)]
type OracleRow = (Vec<u8>, Option<Vec<u8>>, Option<i64>, i64, i64);

/// The pre-P6-V41c per-id summary read (four statements plus one per
/// input), test-only: [`summaries_for`] must equal it slot for slot.
#[cfg(test)]
fn summary_for_oracle(ledger: &Ledger, txid: &Txid) -> Result<TxSummary, CoreError> {
    let conn = ledger.db().conn();
    let labels = load_labels(conn)?;
    let row: Option<OracleRow> = conn
        .prepare(
            "SELECT txid, raw, height, time, instant_locked \
             FROM transactions WHERE txid = ?1",
        )
        .map_err(db_err)?
        .query_row(params![txid.as_bytes()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()
        .map_err(db_err)?;
    let (txid_bytes, raw, height, time, instant_locked) = row.ok_or_else(|| vanished(txid))?;
    let status = ledger
        .status_of(txid)
        .map_err(map_ledger)?
        .ok_or_else(|| CoreError::Other("txid row has no status".into()))?;
    let raw_tx = decode_raw(&raw, txid)?;
    let (received, spent) = amounts_for(conn, &txid_bytes, raw_tx.as_ref())?;
    let label = raw_tx
        .as_ref()
        .and_then(|t| first_labeled_output(t, &ledger.params(), &labels));
    let consolidation = match &raw_tx {
        Some(tx) => consolidation_shape(tx, &txid_bytes, |t, v| is_tracked_coin(conn, t, v))?,
        None => false,
    };
    // P6-AS8: the issue kind (asset create / mint), from the raw bytes.
    let issue = raw_tx.as_ref().and_then(issue_kind);
    // P6-X111: the reward tag (a coinbase paying this wallet), from the same
    // raw bytes (the oracle's per-output lookups).
    let reward = raw_tx.as_ref().and_then(|tx| {
        reward_tag(&ledger.params(), tx, height.map(|h| h as u32), |v| {
            matches!(is_tracked_coin(conn, &txid_bytes, v), Ok(true))
        })
    });
    Ok(TxSummary {
        txid: *txid,
        height: height.map(|h| h as u32),
        timestamp: time,
        status: map_status(status),
        net_sats: received as i64 - spent as i64,
        label,
        instant_locked: instant_locked != 0,
        consolidation,
        issue,
        reward,
        kind: tx_kind(raw_tx.as_ref()),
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

/// The txids whose row is `Confirmed` but not yet `Final` — the rows a
/// [`LedgerEvent::Tip`] apply may flip (ledger `on_tip`: depth ≥ 6 with the
/// PoW frontier covering the 6th confirmation, or a ChainLock). Enumerated
/// *before* the apply: afterwards a flipped row reads `Final` and the flip
/// is invisible (the Tip twin of [`rolled_back_txids`], P5-A3-F1).
///
/// P6-A2f: delegated to [`Ledger::confirmed_txids`] — a status-filtered
/// query served by the partial index `idx_transactions_confirmed`
/// (migration v5), so a tip touches only the `Confirmed` rows instead of
/// walking the whole `transactions` table (P5-A3-F1-R note b).
pub(crate) fn confirmed_txids(ledger: &Ledger) -> Result<Vec<Txid>, CoreError> {
    ledger.confirmed_txids().map_err(map_ledger)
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
            maturing: 20, // P6-X36: the immature-reward part of locked
        };
        let m = map_balances(b);
        assert_eq!(m.confirmed_sats, 100);
        assert_eq!(m.unconfirmed_sats, 30);
        assert_eq!(m.future_locked_sats, 30, "futures only");
        assert_eq!(m.maturing_sats, 20);
    }

    #[test]
    fn txid_from_bytes_round_trips_stored_order() {
        let t = Txid::of(&[0xab; 32]);
        let back = txid_from_bytes(t.as_bytes()).expect("32-byte blob parses");
        assert_eq!(back, t);
        assert!(txid_from_bytes(&[0u8; 31]).is_err());
    }

    // -----------------------------------------------------------------
    // P4F-16 — Fable 033: the batched `history` vs the per-row oracle

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::api::CoreConfig;
    use crate::events::EventBus;
    use crate::wallet_runtime::CoreRuntime;
    use crate::{Chain, Params};
    use rl_primitives::encoding::{Encodable, Encoder};
    use rl_primitives::hash::{Hash160, Hash256};
    use rl_primitives::script::Script;
    use rl_primitives::tx::{AssetTransfer, OutPoint, TxIn, TxOut};
    use rl_store::WalletDb;
    use rl_wallet::ledger::{Ledger, LedgerEvent};
    use std::path::PathBuf;

    const ASSET: &str = "aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff0011";
    /// Header-time bands (Unix seconds): receives 100-199, spends/assets
    /// 200-299 — every height in a band shares one time, so rows tie on
    /// `time` (the `txid DESC` tiebreak gets exercised).
    const T0: i64 = 1_500_000;
    const T1: i64 = 1_550_000;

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

    fn p2pkh(h: [u8; 20]) -> Vec<u8> {
        let mut s = vec![0x76u8, 0xa9, 0x14];
        s.extend_from_slice(&h);
        s.push(0x88);
        s.push(0xac);
        s
    }

    fn addr_str(h: [u8; 20], params: &Params) -> String {
        crate::Address::p2pkh(Hash160::from_stored(h)).display(params)
    }

    fn asset_out(to: [u8; 20], amount: i64) -> Vec<u8> {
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

    fn plain_tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
        RawTx {
            version: 1,
            tx_type: 0,
            inputs,
            outputs,
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    fn zero_input(vout: u32) -> TxIn {
        TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }
    }

    fn fresh_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("rl-hist-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Build a deterministic ledger of `n` transactions mixing what the
    /// history view touches — labelled/mined receives with equal header
    /// times, multi-input spends (mined, pending, unverified, own
    /// broadcast — some with an asset leg), pure asset receipts, asset
    /// sends (RTM fee + change) and unconfirmed receives.
    fn generate(ledger: &mut Ledger, n: usize) {
        let params = ledger.params();
        let mut rng = Lcg::new(0x5EED_C0DE);
        let addrs: Vec<[u8; 20]> = (0..40).map(|_| rng.hash()).collect();
        let chg = rng.hash();
        {
            let conn = ledger.db().conn();
            // All receive addresses are ours (chain 0), else receives
            // would not be relevant; the change address is chain 1.
            for (i, h) in addrs.iter().enumerate() {
                conn.execute(
                    "INSERT INTO addresses (account, chain, derivation_index, address) \
                     VALUES (0, 0, ?1, ?2)",
                    rusqlite::params![i as i64, addr_str(*h, &params)],
                )
                .expect("address row");
            }
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 1, 0, ?1)",
                rusqlite::params![addr_str(chg, &params)],
            )
            .expect("change address row");
            for (i, h) in addrs.iter().take(5).enumerate() {
                conn.execute(
                    "INSERT OR REPLACE INTO address_book (address, label) VALUES (?1, ?2)",
                    rusqlite::params![addr_str(*h, &params), format!("L{i}")],
                )
                .expect("label row");
            }
        }
        // Equal header times across each band, recorded before any tx
        // lands there (this save's `keep` set holds them).
        let mut rows: Vec<(u64, i64)> = Vec::new();
        for h in 100u64..200 {
            rows.push((h, T0));
        }
        for h in 200u64..300 {
            rows.push((h, T1));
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
        let fallback_receive = |ledger: &mut Ledger, i: usize| -> RawTx {
            let tx = plain_tx(
                vec![zero_input(0)],
                vec![TxOut {
                    value: 10_000,
                    script: p2pkh(addrs[i % 40]),
                }],
            );
            mine(ledger, &tx, 100 + (i % 100) as u64);
            tx
        };
        let mut pool: Vec<(Txid, u32)> = Vec::new();
        for i in 0..n {
            let i64 = i as u64;
            match i % 10 {
                // Mined receive to a (mostly) labelled address, band 100-199.
                0..=3 => {
                    let tx = plain_tx(
                        vec![zero_input(0)],
                        vec![TxOut {
                            value: 10_000 + (i64 % 1_000_000) * 7,
                            script: p2pkh(addrs[i % 40]),
                        }],
                    );
                    mine(ledger, &tx, 100 + (i64 % 100));
                    pool.push((tx.txid(), 0));
                }
                // Spent coin(s) → half to a stranger (+ an ASSET leg on
                // the even category), RTM change to the chain-1 address.
                4 | 5 => {
                    if pool.is_empty() {
                        let tx = fallback_receive(ledger, i);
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
                                        rusqlite::params![t.as_bytes().to_vec(), *v as i64],
                                        |r| r.get::<_, i64>(0),
                                    )
                                    .expect("consumed coin tracked") as u64
                            })
                            .sum();
                        let pay = total / 2;
                        let change = total - pay - 1_000;
                        let mut outputs = vec![TxOut {
                            value: pay,
                            script: p2pkh(stranger(i64)),
                        }];
                        if i % 2 == 0 {
                            outputs.push(TxOut {
                                value: 0,
                                script: asset_out(stranger(i64), 3),
                            });
                        }
                        outputs.push(TxOut {
                            value: change,
                            script: p2pkh(chg),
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
                        if i % 7 == 3 {
                            ledger
                                .apply(&LedgerEvent::SeenUnconfirmed {
                                    tx: tx.clone(),
                                    peers: 1,
                                })
                                .expect("unverified spend");
                        } else if i % 7 == 5 {
                            ledger
                                .apply(&LedgerEvent::SeenUnconfirmed {
                                    tx: tx.clone(),
                                    peers: 2,
                                })
                                .expect("pending foreign spend");
                        } else if i % 5 == 2 {
                            ledger
                                .apply(&LedgerEvent::OwnBroadcast { tx })
                                .expect("own broadcast");
                        } else {
                            mine(ledger, &tx, 200 + (i64 % 100));
                        }
                    }
                }
                // Pure asset receipt (0 RTM, no RTM legs).
                6 => {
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
                7 => {
                    let peers = if i % 3 == 0 { 2 } else { 1 };
                    let tx = plain_tx(
                        vec![zero_input(2)],
                        vec![TxOut {
                            value: 4_000 + (i64 % 1_000_000) * 3,
                            script: p2pkh(addrs[i % 40]),
                        }],
                    );
                    ledger
                        .apply(&LedgerEvent::SeenUnconfirmed { tx, peers })
                        .expect("unconfirmed receive");
                }
                // Asset send: consumes a pool coin, pays ASSET + RTM
                // change (its base-RTM row is the fee).
                8 => {
                    if let Some((t, v)) = pool.pop() {
                        let amt: i64 = ledger
                            .db()
                            .conn()
                            .query_row(
                                "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                                rusqlite::params![t.as_bytes().to_vec(), v as i64],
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
                                    script: p2pkh(chg),
                                },
                            ],
                        );
                        mine(ledger, &tx, 200 + (i64 % 100));
                    } else {
                        let tx = fallback_receive(ledger, i);
                        pool.push((tx.txid(), 0));
                    }
                }
                // Unconfirmed spend mix (see category 4/5 for mined).
                9 => {
                    if pool.is_empty() {
                        let tx = fallback_receive(ledger, i);
                        pool.push((tx.txid(), 0));
                    } else {
                        let (t, v) = pool.pop().unwrap();
                        let amt: i64 = ledger
                            .db()
                            .conn()
                            .query_row(
                                "SELECT amount_sat FROM utxos WHERE txid = ?1 AND vout = ?2",
                                rusqlite::params![t.as_bytes().to_vec(), v as i64],
                                |r| r.get(0),
                            )
                            .expect("spend coin tracked");
                        let tx = plain_tx(
                            vec![TxIn {
                                prev_out: OutPoint { txid: t, vout: v },
                                script_sig: vec![],
                                sequence: 0xFFFFFFFF,
                            }],
                            vec![
                                TxOut {
                                    value: amt as u64 / 2,
                                    script: p2pkh(stranger(i64)),
                                },
                                TxOut {
                                    value: amt as u64 - amt as u64 / 2 - 1_000,
                                    script: p2pkh(chg),
                                },
                            ],
                        );
                        match i % 3 {
                            0 => ledger
                                .apply(&LedgerEvent::OwnBroadcast { tx })
                                .expect("own broadcast"),
                            _ => {
                                let peers = if i % 3 == 2 { 2 } else { 1 };
                                ledger
                                    .apply(&LedgerEvent::SeenUnconfirmed { tx, peers })
                                    .expect("unconfirmed spend");
                            }
                        }
                    }
                }
                _ => unreachable!("i % 10 covers 0..10"),
            }
        }
        // Tip far past everything so mined rows re-run the final rule.
        ledger
            .apply(&LedgerEvent::Tip {
                height: 1000,
                pow_verified_through: 1000,
                chainlocked_height: None,
            })
            .expect("advance tip");
    }

    /// A started runtime on a fresh wallet whose ledger already carries
    /// the generated `n` transactions (fed through a second [`Ledger`]
    /// handle on the same WAL file, closed before the runtime opens).
    fn rt_with_ledger(n: usize, tag: &str) -> (PathBuf, CoreRuntime) {
        let dir = fresh_dir(tag);
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db_path = dir.join("wallets").join("w.sqlite");
        let mut ledger = Ledger::create(&db_path, Params::REGTEST).expect("ledger");
        generate(&mut ledger, n);
        drop(ledger);
        let db = WalletDb::create(&db_path).expect("wallet db");
        let cfg = CoreConfig {
            data_dir: dir.join("data"),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        let rt = CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.join("chain"),
            dir.join("wallets"),
            Some(db),
            Some("w".into()),
            Arc::new(EventBus::new(16)),
        )
        .expect("runtime");
        (dir, rt)
    }

    /// The batched [`history`] must match the per-row [`history_oracle`]
    /// byte for byte on a 5,000-row generated ledger — labels, assets,
    /// mixed statuses and equal timestamps all in play (Fable 033).
    /// P6-A2f adds the shapes whose cheap filters moved into SQL: `to`
    /// with `limit`, the `from`+`to`+`limit` combination, the futures
    /// keep-set with `to`, and a keyset-cursor page (page 2 = strictly
    /// after page 1's last row).
    #[test]
    fn history_matches_oracle_on_5000_row_ledger() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(5000, "hist");
        let mut queries: Vec<HistoryQuery> = vec![
            HistoryQuery::default(),
            HistoryQuery {
                label: Some("L0".into()),
                ..Default::default()
            },
            HistoryQuery {
                asset_id: Some(ASSET.to_ascii_lowercase()),
                ..Default::default()
            },
            HistoryQuery {
                asset_id: Some("aa".into()),
                ..Default::default()
            },
            HistoryQuery {
                from: Some(T1),
                to: Some(T1),
                ..Default::default()
            },
            HistoryQuery {
                limit: Some(7),
                ..Default::default()
            },
            HistoryQuery {
                from: Some(T0),
                label: Some("L1".into()),
                limit: Some(100),
                ..Default::default()
            },
            // P6-A2f: `to` together with `limit` (the SQL window + cap).
            HistoryQuery {
                to: Some(T1),
                limit: Some(7),
                ..Default::default()
            },
            HistoryQuery {
                from: Some(T0),
                to: Some(T1),
                limit: Some(3),
                ..Default::default()
            },
            // The futures keep-set in SQL, combined with `to`.
            HistoryQuery {
                futures_only: true,
                to: Some(T1),
                ..Default::default()
            },
        ];
        // A keyset cursor: page 2 strictly after page 1's last row.
        let page1 = history(
            &rt,
            &HistoryQuery {
                limit: Some(7),
                ..Default::default()
            },
        )
        .expect("page 1");
        if let Some(last) = page1.last() {
            queries.push(HistoryQuery {
                before: Some((last.timestamp, last.txid)),
                limit: Some(7),
                ..Default::default()
            });
            queries.push(HistoryQuery {
                before: Some((last.timestamp, last.txid)),
                ..Default::default()
            });
        }
        for q in &queries {
            let fast = history(&rt, q).expect("history");
            let old = history_oracle(&rt, q).expect("history oracle");
            assert_eq!(
                fast, old,
                "history diverged from the per-row oracle for {q:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X152: Received, Sent and the kinds are narrowed in SQL now. Walked
    /// page by page (as the Activity screen loads them) each choice returns
    /// exactly the rows the decoded rules keep of the whole list.
    #[test]
    fn filtered_pages_are_the_rows_the_decoded_rules_keep() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(2000, "hist-kinds");
        {
            // The generated ledger records no spends: a coin is spent by the
            // mined transaction that names it, as the ledger books it, and a
            // second one that names it lost to the first (`on_conflict`).
            let conn = rt.db.as_ref().expect("wallet db").conn();
            let rows: Vec<(Vec<u8>, Option<Vec<u8>>, String)> = conn
                .prepare("SELECT txid, raw, status FROM transactions")
                .and_then(|mut s| {
                    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect()
                })
                .expect("rows");
            let mut lost = 0;
            for (txid, raw, status) in rows {
                let Some(tx) = raw.and_then(|r| RawTx::decode(&mut Decoder::new(&r)).ok()) else {
                    continue;
                };
                if !matches!(status.as_str(), "Confirmed" | "Final") {
                    continue;
                }
                let taken = tx.inputs.iter().any(|i| {
                    conn.query_row(
                        "SELECT EXISTS (SELECT 1 FROM utxos                          WHERE txid = ?1 AND vout = ?2 AND spent_by_txid IS NOT NULL)",
                        params![i.prev_out.txid.as_bytes().to_vec(), i.prev_out.vout as i64],
                        |r| r.get(0),
                    )
                    .expect("spender")
                });
                if taken {
                    lost += 1;
                    conn.execute(
                        "UPDATE transactions SET status = 'Conflicted' WHERE txid = ?1",
                        params![txid],
                    )
                    .expect("conflict");
                    continue;
                }
                for (vin, i) in tx.inputs.iter().enumerate() {
                    conn.execute(
                        "UPDATE utxos SET spent_by_txid = ?1, spent_by_vin = ?2                          WHERE txid = ?3 AND vout = ?4",
                        params![
                            txid,
                            vin as i64,
                            i.prev_out.txid.as_bytes().to_vec(),
                            i.prev_out.vout as i64
                        ],
                    )
                    .expect("spend");
                }
            }
            assert!(lost > 0, "the fixture double-spends somewhere");
        }
        let all = history_oracle(&rt, &HistoryQuery::default()).expect("all rows");
        let kinds = |rtm, futures, assets| TxKinds {
            rtm,
            futures,
            assets,
        };
        let mut kept = Vec::new();
        for direction in [None, Some(Direction::Received), Some(Direction::Sent)] {
            for k in [
                TxKinds::ALL,
                kinds(true, false, false),
                kinds(false, true, false),
                kinds(false, false, true),
                kinds(false, true, true),
                kinds(true, false, true),
                kinds(false, false, false),
            ] {
                for (from, to) in [(None, None), (Some(T1), None), (None, Some(T0))] {
                    let want: Vec<&TxSummary> = all
                        .iter()
                        .filter(|t| k.has(t.kind))
                        .filter(|t| match direction {
                            Some(Direction::Received) => t.net_sats > 0,
                            Some(Direction::Sent) => t.net_sats < 0,
                            None => true,
                        })
                        .filter(|t| from.is_none_or(|f| t.timestamp >= f))
                        .filter(|t| to.is_none_or(|f| t.timestamp <= f))
                        .collect();
                    let mut q = HistoryQuery {
                        direction,
                        kinds: k,
                        from,
                        to,
                        limit: Some(37),
                        ..Default::default()
                    };
                    let mut got: Vec<TxSummary> = Vec::new();
                    loop {
                        let page = history(&rt, &q).expect("page");
                        let Some(last) = page.last() else { break };
                        q.before = Some((last.timestamp, last.txid));
                        let short = page.len() < 37;
                        got.extend(page);
                        if short {
                            break;
                        }
                    }
                    assert_eq!(got.iter().collect::<Vec<_>>(), want, "{direction:?} {k:?}");
                    kept.push((direction, k, want.len()));
                }
            }
        }
        for d in [None, Some(Direction::Received), Some(Direction::Sent)] {
            let n = kept
                .iter()
                .find(|(x, k, _)| *x == d && *k == TxKinds::ALL)
                .map_or(0, |x| x.2);
            assert!(n > 37, "{d:?}: more than one page ({n})");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X152: a history page walks the (time, txid) index alone, in order,
    /// and reads the rows of its page by rowid: no body of another row is
    /// read, whatever the filters (a 900 MB wallet re-read every body for
    /// each page).
    #[test]
    fn a_history_page_reads_only_its_own_rows() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(300, "hist-plan");
        let conn = rt.db.as_ref().expect("wallet db").conn();
        let cursor = Some((T1, txid_from_bytes(&[9u8; 32]).expect("txid")));
        let assets = TxKinds {
            rtm: false,
            futures: false,
            assets: true,
        };
        let futures = TxKinds {
            rtm: false,
            futures: true,
            assets: false,
        };
        for direction in [None, Some(Direction::Received), Some(Direction::Sent)] {
            for kinds in [TxKinds::ALL, assets, futures] {
                for (from, futures_history) in [(None, false), (Some(T0), false), (None, true)] {
                    let q = HistoryQuery {
                        direction,
                        kinds,
                        from,
                        futures_history,
                        ..Default::default()
                    };
                    let (sql, binds) = history_page_sql(&q, cursor, 200);
                    let refs: Vec<&dyn rusqlite::types::ToSql> =
                        binds.iter().map(|b| b.as_ref()).collect();
                    let steps: Vec<String> = conn
                        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                        .and_then(|mut s| {
                            s.query_map(&refs[..], |r| r.get::<_, String>(3))?.collect()
                        })
                        .expect("plan");
                    let plan = steps.join("\n");
                    for step in steps.iter().filter(|s| s.contains("transactions")) {
                        assert!(
                            step.contains("COVERING INDEX")
                                || step.contains("SEARCH transactions USING INDEX idx_transactions_type (<expr>=?)")
                                || step.contains("SEARCH transactions USING INDEX idx_transactions_asset (<expr>>?)")
                                || step.contains("INTEGER PRIMARY KEY")
                                || step.contains("sqlite_autoindex_transactions_1"),
                            "reads rows: {step}\n{plan}"
                        );
                    }
                    assert!(
                        plan.contains("COVERING INDEX idx_transactions_time (time>? AND time<?)")
                            || plan.contains("COVERING INDEX idx_transactions_time (time<?)"),
                        "not one range of the time index:\n{plan}"
                    );
                    assert!(
                        !steps
                            .iter()
                            .any(|s| s == "SCAN t" || s.contains("MULTI-INDEX")),
                        "{plan}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X48: a filtered history paged with a keyset cursor keeps its SQL
    /// filters on page 2. The cursor clause is an `OR`; joined to the other
    /// filters with a bare `AND`, its `time = ? AND txid < ?` branch escaped
    /// them, so rows sharing the cursor's time came back whatever the
    /// Futures keep-set or the `from`/`to` window said. The generated ledger
    /// puts every row of a band on ONE time, so such rows are plentiful.
    #[test]
    fn a_filtered_page_after_a_cursor_keeps_its_filters() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(600, "hist-cursor");
        let conn = rt.db.as_ref().expect("wallet db").conn();
        // Every third unspent coin future-locked: the keep-set interleaves
        // with the other txs inside each equal-time band.
        conn.execute(
            "UPDATE utxos SET flags = flags | ?1 \
             WHERE spent_by_txid IS NULL AND rowid % 3 = 0",
            params![FLAG_FUTURE_LOCKED],
        )
        .expect("flag future locks");
        let futures = future_lock_txids(conn).expect("future keep-set");
        assert!(futures.len() >= 20, "a keep-set of {}", futures.len());
        let check = |q: &HistoryQuery, keep: &dyn Fn(&TxSummary) -> bool| {
            let page = history(&rt, q).expect("history page");
            assert!(
                page.iter().all(keep),
                "a page-2 row escaped the filters of {q:?}"
            );
            assert_eq!(
                page,
                history_oracle(&rt, q).expect("oracle"),
                "history diverged from the per-row oracle for {q:?}"
            );
            page
        };

        // A date window whose cursor sits outside it: `to` below the
        // cursor's band, then `from` above it.
        let all = history(&rt, &HistoryQuery::default()).expect("all rows");
        let at_t1 = all.iter().find(|t| t.timestamp == T1).expect("a T1 row");
        let at_t0 = all.iter().find(|t| t.timestamp == T0).expect("a T0 row");
        let below = check(
            &HistoryQuery {
                to: Some(T0),
                before: Some((at_t1.timestamp, at_t1.txid)),
                ..Default::default()
            },
            &|t: &TxSummary| t.timestamp <= T0,
        );
        assert!(!below.is_empty(), "the T0 band is inside the window");
        check(
            &HistoryQuery {
                from: Some(T1),
                before: Some((at_t0.timestamp, at_t0.txid)),
                ..Default::default()
            },
            &|t: &TxSummary| t.timestamp >= T1,
        );

        // The Futures chip: page 1, then page 2 strictly after its last row.
        let is_future = |t: &TxSummary| futures.contains(t.txid.as_bytes().as_slice());
        let p1 = check(
            &HistoryQuery {
                futures_only: true,
                limit: Some(5),
                ..Default::default()
            },
            &is_future,
        );
        let last = p1.last().expect("a full futures page 1");
        let p2 = check(
            &HistoryQuery {
                futures_only: true,
                before: Some((last.timestamp, last.txid)),
                ..Default::default()
            },
            &is_future,
        );
        assert!(!p2.is_empty(), "the keep-set goes on past page 1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X130: `futures_history` keeps exactly the wallet's transactions
    /// that ARE futures (type 7). A received future that is still locked,
    /// a received future whose coin was spent, and a sent future come back
    /// newest first; a normal payment does not; the cross-check path
    /// agrees; paging with `before` + `limit: 1` walks all three without a
    /// gap or a repeat. `futures_only` keeps its own meaning (the chip).
    #[test]
    fn futures_history_keeps_only_the_wallets_futures() {
        let _g = crate::core::test_guard();
        let dir = fresh_dir("hist-futhist");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db_path = dir.join("wallets").join("w.sqlite");
        let mut ledger = Ledger::create(&db_path, Params::REGTEST).expect("ledger");
        let params = ledger.params();
        let mine = [0x21u8; 20]; // ours — tracked (chain 0)
        let other = [0x31u8; 20]; // external — never inserted
        {
            let conn = ledger.db().conn();
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr_str(mine, &params)],
            )
            .expect("address row");
        }
        // One distinct header time per height, so the order is by time and
        // readable (newest first = the highest height). Recorded before any
        // tx lands at those heights (the save's keep set holds them).
        ledger
            .note_header_times(&[
                (400u64, 1_600_000i64),
                (401, 1_600_010),
                (402, 1_600_020),
                (403, 1_600_030),
                (404, 1_600_040),
            ])
            .expect("note header times");
        let mut mine_at = |tx: &RawTx, height: u64| {
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: tx.clone(),
                    height,
                    block_hash: Hash256::of(b"futhist"),
                })
                .expect("apply Mined")
        };
        // A normal payment to us (must NOT appear in the history).
        let normal = plain_tx(
            vec![zero_input(0)],
            vec![TxOut {
                value: 10_000,
                script: p2pkh(mine),
            }],
        );
        let normal_txid = normal.txid();
        mine_at(&normal, 400);
        // A received future that is still locked (block trigger far ahead).
        let recv_locked = future_tx_hist(
            vec![TxOut {
                value: 5_000,
                script: p2pkh(mine),
            }],
            10_000,
            -1,
        );
        let recv_locked_txid = recv_locked.txid();
        mine_at(&recv_locked, 401);
        // A received future whose coin was spent (no trigger: it matured at
        // once, then a normal spend consumed it).
        let recv_spent = future_tx_hist(
            vec![TxOut {
                value: 7_000,
                script: p2pkh(mine),
            }],
            -1,
            -1,
        );
        let recv_spent_txid = recv_spent.txid();
        mine_at(&recv_spent, 402);
        let spend = plain_tx(
            vec![TxIn {
                prev_out: OutPoint {
                    txid: recv_spent_txid,
                    vout: 0,
                },
                script_sig: vec![],
                sequence: 0xFFFFFFFF,
            }],
            vec![TxOut {
                value: 6_900,
                script: p2pkh(other),
            }],
        );
        let spend_txid = spend.txid();
        mine_at(&spend, 403);
        // P6-X142: an asset payment (with a little RTM beside it).
        let asset_pay = plain_tx(
            vec![zero_input(7)],
            vec![
                TxOut {
                    value: 0,
                    script: asset_out(mine, 50),
                },
                TxOut {
                    value: 300,
                    script: p2pkh(mine),
                },
            ],
        );
        let asset_txid = asset_pay.txid();
        mine_at(&asset_pay, 403);
        // A sent future: consumes our normal coin, pays an external address.
        let mut sent = future_tx_hist(
            vec![TxOut {
                value: 9_900,
                script: p2pkh(other),
            }],
            1,
            -1,
        );
        sent.inputs = vec![TxIn {
            prev_out: OutPoint {
                txid: normal_txid,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }];
        let sent_txid = sent.txid();
        mine_at(&sent, 404);
        drop(ledger);

        let db = WalletDb::create(&db_path).expect("wallet db");
        let cfg = CoreConfig {
            data_dir: dir.join("data"),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        let rt = CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.join("chain"),
            dir.join("wallets"),
            Some(db),
            Some("w".into()),
            Arc::new(EventBus::new(16)),
        )
        .expect("runtime");

        let q = HistoryQuery {
            futures_history: true,
            ..Default::default()
        };
        let got = history(&rt, &q).expect("history");
        let ids: Vec<Txid> = got.iter().map(|t| t.txid).collect();
        assert_eq!(
            ids,
            vec![sent_txid, recv_spent_txid, recv_locked_txid],
            "the three futures, newest first"
        );
        assert!(!ids.contains(&normal_txid), "a normal payment is out");
        // The cross-check path agrees.
        assert_eq!(
            got,
            history_oracle(&rt, &q).expect("oracle"),
            "batched path diverged from the oracle"
        );
        // P6-X142: one kind at a time, and all of them (the asset payment
        // above carries RTM too, so it is in the base view).
        let ask = |rtm: bool, futures: bool, assets: bool| {
            let q = HistoryQuery {
                kinds: TxKinds {
                    rtm,
                    futures,
                    assets,
                },
                ..Default::default()
            };
            let rows = history(&rt, &q).expect("kinds");
            assert_eq!(rows, history_oracle(&rt, &q).expect("oracle"), "{q:?}");
            rows.iter().map(|t| (t.txid, t.kind)).collect::<Vec<_>>()
        };
        let futures_rows: Vec<_> = ids.iter().map(|t| (*t, TxKind::Future)).collect();
        assert_eq!(ask(false, true, false), futures_rows);
        assert_eq!(
            ask(true, false, false),
            vec![(spend_txid, TxKind::Rtm), (normal_txid, TxKind::Rtm)]
        );
        assert_eq!(ask(false, false, true), vec![(asset_txid, TxKind::Asset)]);
        assert_eq!(ask(true, true, true).len(), 6);
        assert_eq!(
            history_kinds(&rt).expect("kinds of the wallet"),
            TxKinds::ALL
        );
        // `futures_only` keeps its meaning: only the still-unspent
        // future-locked coin (the chip is unchanged by this card).
        let chip = history(
            &rt,
            &HistoryQuery {
                futures_only: true,
                ..Default::default()
            },
        )
        .expect("chip");
        assert_eq!(
            chip.iter().map(|t| t.txid).collect::<Vec<_>>(),
            vec![recv_locked_txid],
            "the chip lists the unspent future lock only"
        );
        // Paging: `before` + `limit: 1` walks all three, no gap, no repeat.
        let mut walked: Vec<Txid> = Vec::new();
        let mut page = history(
            &rt,
            &HistoryQuery {
                futures_history: true,
                limit: Some(1),
                ..Default::default()
            },
        )
        .expect("page 1");
        while let Some(last) = page.last().cloned() {
            walked.push(last.txid);
            if walked.len() == ids.len() {
                break;
            }
            page = history(
                &rt,
                &HistoryQuery {
                    futures_history: true,
                    before: Some((last.timestamp, last.txid)),
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .expect("next page");
        }
        assert_eq!(walked, ids, "paging walks every row once, in order");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X144: the Assets page's "Recent activity" read — the newest asset
    /// transactions (newest first, whether they moved RTM or not) with full
    /// detail; a normal payment and a future stay out; `limit` caps.
    #[test]
    fn recent_assets_returns_the_newest_asset_txs_newest_first() {
        let _g = crate::core::test_guard();
        let dir = fresh_dir("hist-assetrec");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db_path = dir.join("wallets").join("w.sqlite");
        let mut ledger = Ledger::create(&db_path, Params::REGTEST).expect("ledger");
        let params = ledger.params();
        let mine = [0x21u8; 20]; // ours — tracked (chain 0)
        {
            let conn = ledger.db().conn();
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr_str(mine, &params)],
            )
            .expect("address row");
        }
        // One distinct header time per height, so the order is by time
        // (newest first = the highest height).
        ledger
            .note_header_times(&[
                (400u64, 1_600_000i64),
                (401, 1_600_010),
                (402, 1_600_020),
                (403, 1_600_030),
            ])
            .expect("note header times");
        let mut mine_at = |tx: &RawTx, height: u64| {
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: tx.clone(),
                    height,
                    block_hash: Hash256::of(b"hist-assetrec"),
                })
                .expect("apply Mined")
        };
        // A normal payment to us (RTM only — must NOT come back).
        let normal = plain_tx(
            vec![zero_input(0)],
            vec![TxOut {
                value: 10_000,
                script: p2pkh(mine),
            }],
        );
        let normal_txid = normal.txid();
        mine_at(&normal, 400);
        // A received asset that moved no RTM (an asset leg only).
        let asset_recv = plain_tx(
            vec![zero_input(1)],
            vec![TxOut {
                value: 0,
                script: asset_out(mine, 100),
            }],
        );
        let asset_recv_txid = asset_recv.txid();
        mine_at(&asset_recv, 401);
        // A received future (a type 7 — must NOT come back).
        let recv_future = future_tx_hist(
            vec![TxOut {
                value: 5_000,
                script: p2pkh(mine),
            }],
            10_000,
            -1,
        );
        let recv_future_txid = recv_future.txid();
        mine_at(&recv_future, 402);
        // An asset payment with a little RTM beside it (the newest).
        let asset_pay = plain_tx(
            vec![zero_input(7)],
            vec![
                TxOut {
                    value: 0,
                    script: asset_out(mine, 50),
                },
                TxOut {
                    value: 300,
                    script: p2pkh(mine),
                },
            ],
        );
        let asset_pay_txid = asset_pay.txid();
        mine_at(&asset_pay, 403);
        drop(ledger);

        let db = WalletDb::create(&db_path).expect("wallet db");
        let cfg = CoreConfig {
            data_dir: dir.join("data"),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        let rt = CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.join("chain"),
            dir.join("wallets"),
            Some(db),
            Some("w".into()),
            Arc::new(EventBus::new(16)),
        )
        .expect("runtime");

        let got = recent_assets(&rt, 5).expect("recent assets");
        assert_eq!(
            got.iter().map(|d| d.summary.txid).collect::<Vec<_>>(),
            vec![asset_pay_txid, asset_recv_txid],
            "the two asset transactions, newest first"
        );
        assert!(
            !got.iter().any(|d| d.summary.txid == normal_txid),
            "the normal payment is out"
        );
        assert!(
            !got.iter().any(|d| d.summary.txid == recv_future_txid),
            "the future is out"
        );
        // Each row carries its full detail.
        assert!(
            got[0].outputs.iter().any(|o| o.asset.is_some()),
            "the newest row's detail shows its asset leg"
        );
        // `limit: 1` gives the newest one.
        let one = recent_assets(&rt, 1).expect("recent assets (limit 1)");
        assert_eq!(one.len(), 1, "limit 1 = one row");
        assert_eq!(one[0].summary.txid, asset_pay_txid, "the newest");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A type-7 future `RawTx` for the history tests (the ledger's own
    /// `future_tx` is `pub(super)` there; same shape: a zero coinbase
    /// input unless replaced, and the encoded [`FutureTx`] payload).
    fn future_tx_hist(outputs: Vec<TxOut>, maturity: i32, lock_time: i32) -> RawTx {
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

    /// Timing evidence for the P4F-16 commit body (run release, ignored):
    /// `cargo test -p rl-core --release history_timing_5000 -- --ignored`.
    #[test]
    #[ignore = "manual timing evidence for the P4F-16 commit body"]
    fn history_timing_5000() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(5000, "timing");
        let q = HistoryQuery::default();
        let best = |f: &dyn Fn() -> Vec<TxSummary>| {
            let mut t = Duration::MAX;
            for _ in 0..3 {
                let s = Instant::now();
                f();
                t = t.min(s.elapsed());
            }
            t
        };
        let fast = best(&|| history(&rt, &q).expect("history"));
        let old = best(&|| history_oracle(&rt, &q).expect("history oracle"));
        eprintln!(
            "history on a 5,000-row ledger (release): batched {fast:?} vs per-row oracle {old:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-A2f cache: the utxo maps rebuild on the first call for a
    /// (path, change counter), hit on the next unchanged call, rebuild
    /// after a committed ledger mutation bumps the counter, and the one
    /// entry slot evicts a different wallet.
    #[test]
    fn history_utxo_maps_cache_is_keyed_by_path_and_change_counter() {
        let _g = crate::core::test_guard();
        utxo_maps_cache_stats_reset();
        let (dir, rt) = rt_with_ledger(500, "cachemap");
        history(&rt, &HistoryQuery::default()).expect("first call");
        history(&rt, &HistoryQuery::default()).expect("second call");
        let (hits, misses) = utxo_maps_cache_stats_reset();
        assert!(
            hits >= 1,
            "the unchanged second call must be a hit ({hits} hits)"
        );
        assert!(
            misses >= 1,
            "the first call must have rebuilt the maps ({misses} misses)"
        );

        // A committed mutation (through a second ledger handle on the same
        // WAL file, the app's own pattern) bumps the counter → rebuild.
        {
            let mut ledger = Ledger::open(dir.join("wallets").join("w.sqlite"), Params::REGTEST)
                .expect("ledger handle");
            ledger
                .note_header_times(&[(400, T0)])
                .expect("header times");
        }
        history(&rt, &HistoryQuery::default()).expect("call after mutation");
        // The window since the previous reset holds exactly that one call.
        let (hits2, misses2) = utxo_maps_cache_stats_reset();
        assert_eq!(hits2, 0, "no hit can ride the stale entry ({hits2})");
        assert_eq!(misses2, 1, "the bump must invalidate the entry ({misses2})");

        // A second wallet misses on the path key and evicts the first.
        let (dir2, rt2) = rt_with_ledger(10, "cachemap2");
        history(&rt2, &HistoryQuery::default()).expect("other wallet");
        history(&rt, &HistoryQuery::default()).expect("first wallet again");
        let (hits3, misses3) = utxo_maps_cache_stats_reset();
        assert_eq!(hits3, 0, "the evicted entry must not be served ({hits3})");
        assert!(misses3 >= 2, "both wallets rebuild ({misses3})");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// Timing evidence for the P6-A2f commit body (run release, ignored):
    /// `cargo test -p rl-core --release history_page_timing_5000 -- --ignored`.
    /// Page 1 and page 3 of a 5,000-row wallet, SQL-push-down vs the
    /// pre-P6-A2f shape (the per-row oracle decodes every table row for
    /// any page — the exact cost fable-findings 022 item 1 measured).
    #[test]
    #[ignore = "manual timing evidence for the P6-A2f commit body"]
    fn history_page_timing_5000() {
        let _g = crate::core::test_guard();
        let (dir, rt) = rt_with_ledger(5000, "pagetiming");
        let best = |f: &dyn Fn() -> Vec<TxSummary>| {
            let mut t = Duration::MAX;
            for _ in 0..3 {
                let s = Instant::now();
                f();
                t = t.min(s.elapsed());
            }
            t
        };
        let q1 = HistoryQuery {
            limit: Some(200),
            ..Default::default()
        };
        // Walk two pages so the cursor lands where page 3 starts.
        let p1 = history(&rt, &q1).expect("page 1");
        let c1 = p1
            .last()
            .map(|r| (r.timestamp, r.txid))
            .expect("page 1 full");
        let q2 = HistoryQuery {
            before: Some(c1),
            limit: Some(200),
            ..Default::default()
        };
        let p2 = history(&rt, &q2).expect("page 2");
        let c2 = p2
            .last()
            .map(|r| (r.timestamp, r.txid))
            .expect("page 2 full");
        let q3 = HistoryQuery {
            before: Some(c2),
            limit: Some(200),
            ..Default::default()
        };
        let fast_p1 = best(&|| history(&rt, &q1).expect("page 1"));
        let fast_p3 = best(&|| history(&rt, &q3).expect("page 3"));
        let old_p1 = best(&|| history_oracle(&rt, &q1).expect("page 1"));
        let old_p3 = best(&|| history_oracle(&rt, &q3).expect("page 3"));
        eprintln!(
            "5,000-row wallet, 200-row pages (release): page 1 {fast_p1:?} (SQL) vs {old_p1:?} \
             (decode-all); page 3 {fast_p3:?} (SQL) vs {old_p3:?} (decode-all)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------
    // P6-BADGE-1 — TxSummary.instant_locked is filled by the queries.

    /// A row that was IS-locked before it mined reports the fact in
    /// `history`, in `tx_detail` and in `summary_for` once it is Final;
    /// a sibling row that never locked stays `false`.
    #[test]
    fn summary_carries_the_instant_lock_fact() {
        let _g = crate::core::test_guard();
        let dir = fresh_dir("islock-map");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db_path = dir.join("wallets").join("w.sqlite");
        let (locked_id, plain_id) = {
            let mut ledger = Ledger::create(&db_path, Params::REGTEST).expect("ledger");
            let params = ledger.params();
            let h1 = [0x7Cu8; 20];
            let h2 = [0x7Du8; 20];
            for (i, h) in [(0, h1), (1, h2)] {
                ledger
                    .db()
                    .conn()
                    .execute(
                        "INSERT INTO addresses (account, chain, derivation_index, address)                          VALUES (0, 0, ?1, ?2)",
                        rusqlite::params![i as i64, addr_str(h, &params)],
                    )
                    .expect("address row");
            }

            // Receive one: seen, IS-locked, then mined.
            let locked = plain_tx(
                vec![zero_input(0)],
                vec![TxOut {
                    value: 10_000,
                    script: p2pkh(h1),
                }],
            );
            let locked_id = locked.txid();
            ledger
                .apply(&LedgerEvent::SeenUnconfirmed {
                    tx: locked.clone(),
                    peers: 2,
                })
                .expect("seen");
            ledger
                .apply(&LedgerEvent::InstantLocked { txid: locked_id })
                .expect("lock");
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: locked,
                    height: 50,
                    block_hash: Hash256::of(b"band"),
                })
                .expect("mined");

            // Receive two: seen and mined, never locked.
            let plain = plain_tx(
                vec![zero_input(1)],
                vec![TxOut {
                    value: 5_000,
                    script: p2pkh(h2),
                }],
            );
            let plain_id = plain.txid();
            ledger
                .apply(&LedgerEvent::SeenUnconfirmed {
                    tx: plain.clone(),
                    peers: 2,
                })
                .expect("seen plain");
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: plain,
                    height: 51,
                    block_hash: Hash256::of(b"band"),
                })
                .expect("mined plain");

            // Far tip: both rows re-run the Final rule (depth >= 6, PoW
            // covered).
            ledger
                .apply(&LedgerEvent::Tip {
                    height: 200,
                    pow_verified_through: 200,
                    chainlocked_height: None,
                })
                .expect("tip");
            (locked_id, plain_id)
        };

        // The runtime paths read the same column.
        let db = WalletDb::create(&db_path).expect("wallet db");
        let cfg = CoreConfig {
            data_dir: dir.join("data"),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        let rt = CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.join("chain"),
            dir.join("wallets"),
            Some(db),
            Some("w".into()),
            Arc::new(EventBus::new(16)),
        )
        .expect("runtime");

        let rows = history(&rt, &HistoryQuery::default()).expect("history");
        let locked_row = rows
            .iter()
            .find(|r| r.txid == locked_id)
            .expect("locked row in history");
        assert!(
            locked_row.instant_locked,
            "a locked-then-mined row keeps its fact in history"
        );
        let plain_row = rows
            .iter()
            .find(|r| r.txid == plain_id)
            .expect("plain row in history");
        assert!(
            !plain_row.instant_locked,
            "a never-locked row stays false in history"
        );

        let detail = tx_detail(&rt, locked_id)
            .expect("detail")
            .expect("detail row");
        assert!(
            detail.summary.instant_locked,
            "the detail page carries the fact"
        );

        let ledger = Ledger::open(&db_path, Params::REGTEST).expect("ledger handle");
        let sum = summary_for(&ledger, &locked_id).expect("summary");
        assert!(sum.instant_locked, "summary_for carries the fact");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------
    // P6-V27 — TxSummary.consolidation, by shape (consolidation spec §3.4)

    fn spend(txid: Txid, vout: u32) -> TxIn {
        TxIn {
            prev_out: OutPoint { txid, vout },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }
    }

    /// The shape rule on its own: type 0, two or more inputs, all own, one
    /// output, paying this wallet. Each clause alone turns it off.
    #[test]
    fn consolidation_shape_needs_every_clause() {
        let own_out = |n: usize| -> Vec<TxOut> {
            (0..n)
                .map(|_| TxOut {
                    value: 1_000,
                    script: p2pkh([0x11; 20]),
                })
                .collect()
        };
        let parent = Txid::of(b"v27-parent");
        let two_in = vec![spend(parent, 0), spend(parent, 1)];
        let all_own = |_: &[u8], _: u32| -> Result<bool, CoreError> { Ok(true) };
        let id = [0x42u8; 32];

        let tx = plain_tx(two_in.clone(), own_out(1));
        assert!(consolidation_shape(&tx, &id, all_own).unwrap());

        let one_in = plain_tx(vec![spend(parent, 0)], own_out(1));
        assert!(
            !consolidation_shape(&one_in, &id, all_own).unwrap(),
            "a 1-input self-send is not a consolidation"
        );
        let two_out = plain_tx(two_in.clone(), own_out(2));
        assert!(!consolidation_shape(&two_out, &id, all_own).unwrap());
        let mut special = plain_tx(two_in.clone(), own_out(1));
        special.version = 3;
        special.tx_type = 7;
        assert!(
            !consolidation_shape(&special, &id, all_own).unwrap(),
            "a special transaction (a future self-send) is not one"
        );
        let foreign_in = |t: &[u8], v: u32| -> Result<bool, CoreError> {
            Ok(!(t == parent.as_bytes().as_slice() && v == 1))
        };
        assert!(!consolidation_shape(&tx, &id, foreign_in).unwrap());
        let foreign_out = |t: &[u8], _: u32| -> Result<bool, CoreError> { Ok(t != id.as_slice()) };
        assert!(
            !consolidation_shape(&tx, &id, foreign_out).unwrap(),
            "two own coins paid away (a normal send) are not one"
        );
    }

    /// The four readers (`history`, its oracle, `tx_detail` and the
    /// `TxChanged` summary with its oracle) set the field from the ledger:
    /// a 2-input → 1-own-output tx is titled; a 1-input self-send, a normal
    /// 2-input send, a tx with a foreign input and a 2-output self-send are
    /// not. Every other summary value is the same as before.
    #[test]
    fn summaries_flag_a_consolidation_by_shape() {
        let _g = crate::core::test_guard();
        let dir = fresh_dir("v27-shape");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db_path = dir.join("wallets").join("w.sqlite");
        let h1 = [0x5Au8; 20];
        let h2 = [0x5Bu8; 20];
        let foreign = [0x5Cu8; 20];
        let out = |h: [u8; 20], value: u64| TxOut {
            value,
            script: p2pkh(h),
        };
        let (fund, combine, self_send, normal, mixed, two_out) = {
            let mut ledger = Ledger::create(&db_path, Params::REGTEST).expect("ledger");
            let params = ledger.params();
            for (i, h) in [(0, h1), (1, h2)] {
                ledger
                    .db()
                    .conn()
                    .execute(
                        "INSERT INTO addresses (account, chain, derivation_index, address) \
                         VALUES (0, 0, ?1, ?2)",
                        rusqlite::params![i as i64, addr_str(h, &params)],
                    )
                    .expect("address row");
            }
            // Eight own coins of 10,000 sat in one funding tx.
            let fund = plain_tx(
                vec![zero_input(0)],
                (0..8).map(|_| out(h1, 10_000)).collect(),
            );
            let f = fund.txid();
            let combine = plain_tx(vec![spend(f, 0), spend(f, 1)], vec![out(h2, 19_000)]);
            let self_send = plain_tx(vec![spend(f, 2)], vec![out(h1, 9_000)]);
            let normal = plain_tx(vec![spend(f, 3), spend(f, 4)], vec![out(foreign, 19_000)]);
            let mixed = plain_tx(vec![spend(f, 5), zero_input(7)], vec![out(h1, 19_000)]);
            let two_out = plain_tx(
                vec![spend(f, 6), spend(f, 7)],
                vec![out(h1, 9_000), out(h2, 9_000)],
            );
            for (tx, height) in [
                (&fund, 50),
                (&combine, 51),
                (&self_send, 51),
                (&normal, 51),
                (&mixed, 51),
                (&two_out, 51),
            ] {
                ledger
                    .apply(&LedgerEvent::Mined {
                        tx: tx.clone(),
                        height,
                        block_hash: Hash256::of(b"v27-band"),
                    })
                    .expect("mined");
            }
            (
                fund.txid(),
                combine.txid(),
                self_send.txid(),
                normal.txid(),
                mixed.txid(),
                two_out.txid(),
            )
        };
        let db = WalletDb::create(&db_path).expect("wallet db");
        let cfg = CoreConfig {
            data_dir: dir.join("data"),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        let rt = CoreRuntime::new(
            cfg,
            Params::REGTEST,
            dir.join("chain"),
            dir.join("wallets"),
            Some(db),
            Some("w".into()),
            Arc::new(EventBus::new(16)),
        )
        .expect("runtime");

        let want = [
            (fund, false, "the funding receive"),
            (combine, true, "2 own inputs -> 1 own output"),
            (self_send, false, "a 1-input self-send"),
            (normal, false, "a normal 2-input send"),
            (mixed, false, "a foreign input"),
            (two_out, false, "two outputs"),
        ];
        let rows = history(&rt, &HistoryQuery::default()).expect("history");
        let oracle = history_oracle(&rt, &HistoryQuery::default()).expect("oracle");
        assert_eq!(rows, oracle, "the batched history equals its oracle");
        let ledger = Ledger::open(&db_path, Params::REGTEST).expect("ledger handle");
        for (id, flag, what) in want {
            let row = rows.iter().find(|r| r.txid == id).expect("row in history");
            assert_eq!(row.consolidation, flag, "history: {what}");
            let detail = tx_detail(&rt, id).expect("detail").expect("detail row");
            assert_eq!(detail.summary, *row, "tx_detail's summary: {what}");
            let sum = summary_for(&ledger, &id).expect("summary");
            assert_eq!(sum, *row, "summary_for: {what}");
            assert_eq!(
                summary_for_oracle(&ledger, &id).expect("oracle summary"),
                sum,
                "summary oracle: {what}"
            );
        }
        // Additive only: the combine row's other values are what they
        // were (net = −fee, no label, mined at 51).
        let c = rows.iter().find(|r| r.txid == combine).unwrap();
        assert_eq!(c.net_sats, -1_000);
        assert_eq!(c.label, None);
        assert_eq!(c.height, Some(51));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── P6-M9: a foreign input's address from its P2PKH scriptSig ─────────

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// The secp256k1 generator G (private key 1), compressed and
    /// uncompressed: its hash160s are the well-known Bitcoin vectors
    /// (1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMH / 1EHNa6Q4Jz2uvNExL497mE43ikXhwF6kZm),
    /// so the expected key hashes do not come from the code under test.
    const G_COMPRESSED: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    const G_UNCOMPRESSED: &str = "0479be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798\
                                  483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";

    /// A 71-byte DER-shaped signature + SIGHASH_ALL (the bytes are never
    /// verified here — only the push shape matters).
    fn der_sig() -> Vec<u8> {
        let mut sig = vec![0x30, 0x44, 0x02, 0x20];
        sig.extend([0x11; 32]);
        sig.extend([0x02, 0x20]);
        sig.extend([0x22; 32]);
        sig.push(0x01);
        sig
    }

    /// `<sig> <pubkey>` as two direct pushes (Core's P2PKH spend).
    fn p2pkh_sig_script(key: &[u8]) -> Vec<u8> {
        let sig = der_sig();
        let mut s = vec![u8::try_from(sig.len()).expect("short sig")];
        s.extend(&sig);
        s.push(u8::try_from(key.len()).expect("short key"));
        s.extend(key);
        s
    }

    #[test]
    fn a_compressed_key_spend_names_its_address() {
        let addr = p2pkh_spender(&p2pkh_sig_script(&unhex(G_COMPRESSED))).expect("an address");
        let want: [u8; 20] = unhex("751e76e8199196d454941c45d1b3a323f1433bd6")
            .try_into()
            .expect("20 bytes");
        assert_eq!(addr, Address::p2pkh(Hash160::from_stored(want)));
        // The mainnet form (prefix 60), computed outside the codebase.
        assert_eq!(
            addr.display(&Params::MAINNET),
            "RKxTdfmtxtfLDKZBgx6SvNkBtNu9jRYnLh"
        );
    }

    #[test]
    fn an_uncompressed_key_spend_names_its_address() {
        let addr = p2pkh_spender(&p2pkh_sig_script(&unhex(G_UNCOMPRESSED))).expect("an address");
        let want: [u8; 20] = unhex("91b24bf9f5288532960ac687abb035127b1d28a5")
            .try_into()
            .expect("20 bytes");
        assert_eq!(addr, Address::p2pkh(Hash160::from_stored(want)));
        assert_eq!(
            addr.display(&Params::MAINNET),
            "RNZZecHLuoqUzNc9oE8ErkPFV1zJdvDBAH"
        );
    }

    #[test]
    fn a_non_standard_script_sig_has_no_address() {
        let key = unhex(G_COMPRESSED);
        // A P2SH-style spend: OP_0 <sig> <redeem script> — not two pushes
        // of sig + key.
        let mut multisig = vec![0x00];
        multisig.extend(p2pkh_sig_script(&key));
        assert_eq!(p2pkh_spender(&multisig), None, "OP_0 first");
        // A trailing opcode after the key.
        let mut trailing = p2pkh_sig_script(&key);
        trailing.push(0xac);
        assert_eq!(p2pkh_spender(&trailing), None, "bytes after the key");
        // A key of the wrong length / prefix.
        assert_eq!(
            p2pkh_spender(&p2pkh_sig_script(&key[..32])),
            None,
            "32 bytes is no key"
        );
        let mut bad_prefix = key.clone();
        bad_prefix[0] = 0x04;
        assert_eq!(
            p2pkh_spender(&p2pkh_sig_script(&bad_prefix)),
            None,
            "a 33-byte key must start 02/03"
        );
        // The first push is not a DER signature.
        let mut not_der = p2pkh_sig_script(&key);
        not_der[1] = 0x31;
        assert_eq!(p2pkh_spender(&not_der), None, "no DER signature");
        // A truncated push (the length byte runs past the end).
        let cut = &p2pkh_sig_script(&key)[..50];
        assert_eq!(p2pkh_spender(cut), None, "truncated");
        // A lone signature (a P2PK spend): one push only.
        let sig = der_sig();
        let mut p2pk = vec![u8::try_from(sig.len()).expect("short sig")];
        p2pk.extend(&sig);
        assert_eq!(p2pkh_spender(&p2pk), None, "P2PK has no key push");
    }

    #[test]
    fn an_empty_script_sig_has_no_address() {
        assert_eq!(p2pkh_spender(&[]), None);
    }

    // ── P6-V41c (finding 069 item 4): one batched read per flush ─────────

    /// Every txid of a generated ledger, in txid order.
    fn all_txids(ledger: &Ledger) -> Vec<Txid> {
        let conn = ledger.db().conn();
        let mut stmt = conn
            .prepare("SELECT txid FROM transactions ORDER BY txid")
            .expect("prepare");
        stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))
            .expect("query")
            .map(|b| txid_from_bytes(&b.expect("row")).expect("txid"))
            .collect()
    }

    /// Item 4: the flush's summary read issues the same number of SQL
    /// statements for 1 row as for 200 (the address book once, the tx rows
    /// in one `IN (…)` read, the coins they create and spend in another) —
    /// not 4 + one per input for each row.
    #[test]
    fn summaries_for_reads_a_constant_number_of_statements() {
        let dir = fresh_dir("v41c-sum-count");
        let mut ledger = Ledger::create(dir.join("w.sqlite"), Params::REGTEST).expect("ledger");
        generate(&mut ledger, 400);
        let ids = all_txids(&ledger);
        assert!(ids.len() >= 200, "{} txs", ids.len());
        let stmts = |ids: &[Txid]| {
            SUMMARY_STMTS.with(|c| c.set(0));
            let out = summaries_for(&ledger, ids).expect("summaries");
            assert_eq!(out.len(), ids.len(), "one slot per txid");
            SUMMARY_STMTS.with(|c| c.get())
        };
        let one = stmts(&ids[..1]);
        let many = stmts(&ids[..200]);
        assert_eq!(one, many, "statements for 1 row vs 200 rows");
        assert!(many <= 3, "{many} statements per flush");
        drop(ledger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Item 4: the batched read equals the per-id read slot for slot — a
    /// missing id, repeated ids, an undecodable raw body and (when the
    /// schema lets a test write one) a corrupt status included.
    #[test]
    fn summaries_for_equals_the_per_id_read() {
        let dir = fresh_dir("v41c-sum-eq");
        let mut ledger = Ledger::create(dir.join("w.sqlite"), Params::REGTEST).expect("ledger");
        generate(&mut ledger, 400);
        let ids = all_txids(&ledger);
        {
            let conn = ledger.db().conn();
            conn.execute(
                "UPDATE transactions SET raw = x'0102' WHERE txid = ?1",
                params![ids[0].as_bytes()],
            )
            .expect("corrupt raw");
            let _ = conn.execute(
                "UPDATE transactions SET status = 'Bogus' WHERE txid = ?1",
                params![ids[1].as_bytes()],
            );
        }
        let mut list = ids.clone();
        list.push(Txid::from_stored([0xEE; 32]));
        list.extend_from_slice(&ids[..5]);
        let slots = summaries_for(&ledger, &list).expect("summaries");
        assert_eq!(slots.len(), list.len());
        let mut spends = 0;
        for (id, slot) in list.iter().zip(&slots) {
            match (slot, summary_for_oracle(&ledger, id)) {
                (None, Err(e)) => assert_eq!(e.to_string(), vanished(id).to_string()),
                (Some(Ok(a)), Ok(b)) => {
                    assert_eq!(a, &b, "{id}");
                    spends += usize::from(a.net_sats < 0);
                }
                (Some(Err(a)), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{id}"),
                (a, b) => panic!("{id}: batched {a:?} vs per-id {b:?}"),
            }
            match (summary_for(&ledger, id), summary_for_oracle(&ledger, id)) {
                (Ok(a), Ok(b)) => assert_eq!(a, b),
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                (a, b) => panic!("{id}: summary_for {a:?} vs per-id {b:?}"),
            }
        }
        assert!(
            spends > 0,
            "the fixture's spends exercise the input amounts"
        );
        assert!(
            matches!(slots[0], Some(Err(_))),
            "the undecodable body errs"
        );
        drop(ledger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------
    // P6-X111 — the reward tag of a coinbase paying this wallet

    /// A coinbase (type 5) with the given outputs (the miner's output is a
    /// full subsidy; the smartnode one sits in the window — exactly the
    /// 20 % share of the subsidy at `h`).
    fn coinbase(params: &Params, h: u32, node_value: u64) -> RawTx {
        use rl_wallet::smartnode::reward::block_subsidy;
        let subsidy = block_subsidy(params, h);
        RawTx {
            version: 1,
            tx_type: u16::from(TxType::Coinbase.to_u8()),
            inputs: vec![zero_input(0)],
            outputs: vec![
                TxOut {
                    value: node_value,
                    script: p2pkh([0x11; 20]),
                },
                TxOut {
                    value: subsidy,
                    script: p2pkh([0x22; 20]),
                },
            ],
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    #[test]
    fn reward_tag_classifies_a_coinbase_paying_the_wallet() {
        use rl_wallet::smartnode::reward::{block_subsidy, smartnode_share};
        let params = Params::REGTEST;
        let h = 10u32;
        let subsidy = block_subsidy(&params, h);
        let share = smartnode_share(subsidy); // exactly the 20 % share
        assert!(
            share < subsidy * 75 / 100,
            "the share sits under the miner's"
        );

        let tx = coinbase(&params, h, share);

        // A coinbase paying the 20 % share = a smartnode reward (v1 reads
        // `SmartnodeLikely` as Node: no known nodes).
        assert_eq!(
            reward_tag(&params, &tx, Some(h), |v| v == 0),
            Some(RewardTag::Node)
        );
        // The miner's own output (the full subsidy, over the 75 % cap) = Mined.
        assert_eq!(
            reward_tag(&params, &tx, Some(h), |v| v == 1),
            Some(RewardTag::Mined)
        );
        // Both outputs pay the wallet = MinedAndNode.
        assert_eq!(
            reward_tag(&params, &tx, Some(h), |_| true),
            Some(RewardTag::MinedAndNode)
        );
        // A coinbase that pays the wallet nothing = None (no paying output
        // classifies).
        assert_eq!(reward_tag(&params, &tx, Some(h), |_| false), None);
        // An unconfirmed coinbase (no height, no subsidy) = None.
        assert_eq!(reward_tag(&params, &tx, None, |v| v == 0), None);
        // A NORMAL (type 0) tx with the same outputs and amounts = None.
        let mut normal = tx.clone();
        normal.tx_type = 0;
        assert_eq!(reward_tag(&params, &normal, Some(h), |v| v == 0), None);
    }
}
