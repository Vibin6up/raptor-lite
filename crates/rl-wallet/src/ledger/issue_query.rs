//! Asset issue queries (P6-AS5, asset-create spec §3.4): the asset creates
//! (type 8) and mints (type 10) this wallet's ledger holds, read straight
//! from `transactions` by the first four raw bytes (`03 00 08 00` and
//! `03 00 0a 00`: nVersion 3 with the special type). No table and no
//! migration: the stored raw is the record. Every row is decoded again and
//! must hash to its own txid; a row that does not decode, or whose bytes do
//! not hash to the txid it is filed under, is skipped (rule 5: disk data is
//! never trusted, and never panics).
//!
//! Which rows count:
//!
//! - **Creates** — any type-8 row that is not Conflicted or Dropped (a
//!   rejected own send is undone and leaves no row at all) and that is
//!   either our own broadcast (`is_own = 1`) or in a block. A restored
//!   wallet's own creates carry no `is_own` flag (it is set only by the
//!   broadcast path), so a confirmed create counts whoever broadcast it; an
//!   unconfirmed one counts only when we sent it. Ownership (the owner key)
//!   is decided by the caller, which holds the keys.
//! - **Mints** — any type-10 row that is not Conflicted or Dropped,
//!   whatever its origin. A mint counts as confirmed only in a block
//!   (Confirmed or Final). An unconfirmed row comes with its origin
//!   (`is_own`) and its payload: the caller counts it as pending only when
//!   it is our own broadcast or its signature is the owner's (P6-AS6, A5
//!   review C1: any peer can hand the wallet an unconfirmed tx that pays
//!   one of its addresses, and a junk mint must not block minting) over
//!   the tx's own inputs (P6-AS7, A6 review C4: an owner's payload copied
//!   onto other inputs is one no node accepts).

use rl_primitives::asset_tx::{MintAssetTx, NewAssetTx, asset_id_for_txid};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{RawTx, inputs_hash};
use rusqlite::Connection;

use super::LedgerError;

/// One asset create from the ledger: the decoded tx and payload, the asset
/// id it made (the creating txid in display hex, `asset_id_for_txid`) and
/// whether it is in a block.
#[derive(Clone, Debug)]
pub struct StoredCreate {
    /// The creating tx, decoded from its stored raw.
    pub tx: RawTx,
    /// Its `CNewAssetTx` payload.
    pub payload: NewAssetTx,
    /// The asset id: the creating txid in display hex.
    pub asset_id: String,
    /// In a block (Confirmed or Final).
    pub confirmed: bool,
}

/// One mint from the ledger: the asset id its payload names, whether it is
/// in a block, whether this wallet broadcast it, and the payload itself
/// (its `vchSig` decides whether an unconfirmed mint of another origin
/// counts as pending).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMint {
    /// The payload's `assetId`, exactly as stored (Core matches it as a
    /// string, so no case folding).
    pub asset_id: String,
    /// In a block (Confirmed or Final).
    pub confirmed: bool,
    /// Our own broadcast (`is_own = 1`).
    pub is_own: bool,
    /// The payload's `inputsHash` is the hash of this tx's own inputs (Core
    /// checks it: providertx.cpp `CheckInputsHash`).
    pub inputs_match: bool,
    /// Its `CMintAssetTx` payload.
    pub payload: MintAssetTx,
}

const LIVE: &str = "status NOT IN ('Conflicted', 'Dropped')";
const IN_BLOCK: &str = "height IS NOT NULL AND status IN ('Confirmed', 'Final')";

/// The ledger's asset creates (see the module doc for which rows count), in
/// stored order. Rows that do not decode or hash to their txid are skipped.
pub fn asset_creates(conn: &Connection) -> Result<Vec<StoredCreate>, LedgerError> {
    let sql = format!(
        "SELECT txid, raw, ({IN_BLOCK}), is_own = 1 FROM transactions \
         WHERE substr(raw, 3, 2) = X'0800' AND substr(raw, 1, 4) = X'03000800' AND {LIVE} \
         AND (is_own = 1 OR ({IN_BLOCK})) ORDER BY rowid"
    );
    let mut out = Vec::new();
    for (txid, raw, confirmed, _) in rows(conn, &sql)? {
        let Some(tx) = checked_tx(&txid, &raw) else {
            continue;
        };
        let Ok(payload) = NewAssetTx::from_payload(&tx.extra_payload) else {
            continue;
        };
        out.push(StoredCreate {
            asset_id: asset_id_for_txid(&tx.txid()),
            tx,
            payload,
            confirmed,
        });
    }
    Ok(out)
}

/// The ledger's live mints (see the module doc), in stored order. Rows that
/// do not decode or hash to their txid are skipped.
pub fn asset_mints(conn: &Connection) -> Result<Vec<StoredMint>, LedgerError> {
    let sql = format!(
        "SELECT txid, raw, ({IN_BLOCK}), is_own = 1 FROM transactions \
         WHERE substr(raw, 3, 2) = X'0a00' AND substr(raw, 1, 4) = X'03000a00' AND {LIVE} \
         ORDER BY rowid"
    );
    let mut out = Vec::new();
    for (txid, raw, confirmed, is_own) in rows(conn, &sql)? {
        let Some(tx) = checked_tx(&txid, &raw) else {
            continue;
        };
        let Ok(payload) = MintAssetTx::from_payload(&tx.extra_payload) else {
            continue;
        };
        out.push(StoredMint {
            asset_id: payload.asset_id.clone(),
            confirmed,
            is_own,
            inputs_match: payload.inputs_hash == inputs_hash(&tx.inputs),
            payload,
        });
    }
    Ok(out)
}

/// txid, raw, in a block, our own broadcast.
type Row = (Vec<u8>, Vec<u8>, bool, bool);

fn rows(conn: &Connection, sql: &str) -> Result<Vec<Row>, LedgerError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<Vec<Row>, _>>()?;
    Ok(rows)
}

/// The decoded tx when the raw decodes, re-encodes to the same hash and
/// that hash is the txid the row is filed under; `None` otherwise.
fn checked_tx(txid: &[u8], raw: &[u8]) -> Option<RawTx> {
    let filed: [u8; 32] = txid.try_into().ok()?;
    let filed = Hash256::from_stored(filed);
    let tx = RawTx::decode(&mut Decoder::new(raw)).ok()?;
    (Hash256::of(raw) == filed && tx.txid() == filed).then_some(tx)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{addr_string, p2pkh_script, temp_ledger};
    use super::super::{Ledger, LedgerEvent};
    use super::*;
    use rl_primitives::encoding::{Encodable, Encoder};
    use rl_primitives::hash::Hash160;
    use rl_primitives::network::Params;
    use rl_primitives::tx::{OutPoint, TxIn, TxOut, Txid};
    use rusqlite::params;

    const OURS: [u8; 20] = [0x11; 20];

    fn add_address(ledger: &Ledger, h: [u8; 20]) {
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                params![addr_string(h, &Params::REGTEST)],
            )
            .expect("address row");
    }

    fn create_payload(name: &str) -> NewAssetTx {
        NewAssetTx {
            version: 1,
            name: name.into(),
            updatable: true,
            is_unique: false,
            max_mint_count: 3,
            decimal_point: 2,
            reference_hash: String::new(),
            fee: 100,
            distribution_type: 0,
            target_address: Hash160::from_stored(OURS),
            issue_frequency: 0,
            amount: 1_000 * 100_000_000,
            owner_address: Hash160::from_stored(OURS),
            collateral_address: Hash160::ZERO,
            sub_asset: None,
            ex_chain_type: 0,
            external_payout_script: Vec::new(),
            external_txid: Hash256::ZERO,
            external_confirmations: 0,
            inputs_hash: Hash256::ZERO,
        }
    }

    fn special(tx_type: u16, payload: Vec<u8>, seed: u8) -> RawTx {
        RawTx {
            version: 3,
            tx_type,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Txid::from_stored([seed; 32]),
                    vout: 0,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_ffff,
            }],
            outputs: vec![TxOut {
                value: 5_000,
                script: p2pkh_script(OURS),
            }],
            nlocktime: 0,
            extra_payload: payload,
        }
    }

    fn create_tx(name: &str, seed: u8) -> RawTx {
        special(8, create_payload(name).to_payload(), seed)
    }

    fn mint_tx(asset_id: &str, seed: u8) -> RawTx {
        let m = MintAssetTx {
            version: 1,
            asset_id: asset_id.into(),
            fee: 100,
            inputs_hash: Hash256::ZERO,
            sig: vec![0; 65],
        };
        special(10, m.to_payload(), seed)
    }

    fn mined(ledger: &mut Ledger, tx: &RawTx, height: u64) {
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx.clone(),
                height,
                block_hash: Hash256::from_stored([height as u8; 32]),
            })
            .expect("mined");
    }

    fn own(ledger: &mut Ledger, tx: &RawTx) {
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
            .expect("own broadcast");
    }

    #[test]
    fn creates_are_own_or_in_a_block_and_never_conflicted_or_dropped() {
        let (_p, mut ledger) = temp_ledger("issue-creates");
        add_address(&ledger, OURS);
        let pending_own = create_tx("PENDINGOWN", 1);
        let mined_any = create_tx("MINEDANY", 2);
        let relayed = create_tx("RELAYED", 3);
        let conflicted = create_tx("CONFLICTED", 4);
        let dropped = create_tx("DROPPED", 5);
        own(&mut ledger, &pending_own);
        mined(&mut ledger, &mined_any, 7);
        ledger
            .apply(&LedgerEvent::SeenUnconfirmed {
                tx: relayed.clone(),
                peers: 1,
            })
            .expect("seen");
        own(&mut ledger, &conflicted);
        ledger
            .apply(&LedgerEvent::Conflict {
                txid: conflicted.txid(),
                by: Txid::from_stored([9; 32]),
            })
            .expect("conflict");
        own(&mut ledger, &dropped);
        ledger
            .apply(&LedgerEvent::Dropped {
                txid: dropped.txid(),
            })
            .expect("dropped");

        let got = asset_creates(ledger.db().conn()).expect("query");
        let names: Vec<(&str, bool)> = got
            .iter()
            .map(|c| (c.payload.name.as_str(), c.confirmed))
            .collect();
        assert_eq!(names, vec![("PENDINGOWN", false), ("MINEDANY", true)]);
        assert_eq!(got[1].asset_id, mined_any.txid().to_display_hex());
        assert_eq!(got[1].tx, mined_any);
    }

    #[test]
    fn mints_count_live_rows_and_only_blocks_confirm_them() {
        let (_p, mut ledger) = temp_ledger("issue-mints");
        add_address(&ledger, OURS);
        let id = "ab".repeat(32);
        let in_block = mint_tx(&id, 1);
        let waiting = mint_tx(&id, 2);
        let other = mint_tx(&"cd".repeat(32), 3);
        let dropped = mint_tx(&id, 4);
        mined(&mut ledger, &in_block, 7);
        own(&mut ledger, &waiting);
        mined(&mut ledger, &other, 8);
        own(&mut ledger, &dropped);
        ledger
            .apply(&LedgerEvent::Dropped {
                txid: dropped.txid(),
            })
            .expect("dropped");

        let got = asset_mints(ledger.db().conn()).expect("query");
        let rows: Vec<(&str, bool, bool)> = got
            .iter()
            .map(|m| (m.asset_id.as_str(), m.confirmed, m.is_own))
            .collect();
        let cd = "cd".repeat(32);
        assert_eq!(
            rows,
            vec![
                (id.as_str(), true, false),
                (id.as_str(), false, true),
                (cd.as_str(), true, false),
            ]
        );
        // `mint_tx` leaves the inputs hash zero: none of these names its
        // own inputs (P6-AS7, A6 review C4).
        assert!(got.iter().all(|m| !m.inputs_match));
        let mut bound = mint_tx(&id, 5);
        bound.extra_payload = MintAssetTx {
            inputs_hash: inputs_hash(&bound.inputs),
            ..got[1].payload.clone()
        }
        .to_payload();
        mined(&mut ledger, &bound, 9);
        let again = asset_mints(ledger.db().conn()).expect("query");
        assert!(again.last().expect("the bound mint").inputs_match);
        // The payload rides along: its `vchSig` decides whether a pending
        // mint of another origin counts (P6-AS6, A5 review C1).
        assert_eq!(
            got[1].payload,
            MintAssetTx::from_payload(&waiting.extra_payload).expect("payload")
        );
    }

    #[test]
    fn a_row_that_does_not_hash_to_its_txid_or_decode_is_skipped() {
        let (_p, mut ledger) = temp_ledger("issue-corrupt");
        add_address(&ledger, OURS);
        let good = create_tx("GOOD", 1);
        let swapped = create_tx("SWAPPED", 2);
        let garbled = create_tx("GARBLED", 3);
        let bad_payload = special(8, vec![1, 2, 3], 4);
        for tx in [&good, &swapped, &garbled, &bad_payload] {
            mined(&mut ledger, tx, 7);
        }
        let conn = ledger.db().conn();
        // A row whose raw is another tx's bytes: filed under the wrong txid.
        let mut e = Encoder::new();
        good.encode(&mut e).expect("encode");
        let good_raw = e.finish();
        conn.execute(
            "UPDATE transactions SET raw = ?1 WHERE txid = ?2",
            params![good_raw, swapped.txid().as_bytes().to_vec()],
        )
        .expect("swap raw");
        // A row cut short: the right prefix, bytes that do not decode.
        conn.execute(
            "UPDATE transactions SET raw = X'0300080001' WHERE txid = ?1",
            params![garbled.txid().as_bytes().to_vec()],
        )
        .expect("garble raw");

        let got = asset_creates(conn).expect("query");
        let names: Vec<&str> = got.iter().map(|c| c.payload.name.as_str()).collect();
        assert_eq!(names, vec!["GOOD"]);
    }
}
