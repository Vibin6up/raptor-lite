//! Asset-transfer selection and builder tests (P4-B3-1; spec 06 §3.6, §6.8).
//!
//! The byte-exact reference is the Core-recorded
//! `test-vectors/assets/asset_transfer.json` (develop@458a069): a 1.5-asset
//! send whose change is 98.5 assets. `Script::p2pkh_asset_transfer` must
//! rebuild both asset outputs byte-for-byte, and `select_asset` +
//! `build_asset` reproduce the whole shape — asset outputs at 0 RTM, the
//! per-id sum rule, `validateAmount` decimals, unique-range re-appearance,
//! the miner fee funded by a separate RTM coin (never an asset coin).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetMeta, AssetTransfer, OutPoint, TxOut, Txid};
use rl_wallet::builder::{self, BuildError, KeyPath, KeySource, PrevOut, SpendInput};
use rl_wallet::coinselect::{
    AssetCoin, FeeRate, SelectError, combine_unique_ranges, fee_for_size, p2pkh_tx_size,
    select_asset,
};
use rl_wallet::keys::Keychain;
use rl_wallet::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus, UtxoView,
};

/// One RTM / one whole asset coin, in satoshi / base units.
const COIN: i64 = 100_000_000;

const VEC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/assets/asset_transfer.json"
);

/// The vector's asset id (display hex of the creating NewAsset txid).
const ASSET_ID: &str = "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314";

/// A second, unique asset id (64-hex placeholder, never minted anywhere).
const UNIQ_ID: &str = "aa11bb22cc33dd44ee55ff66aa77bb88cc99dd00ee11ff22aa33bb44cc55dd66";

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd-length hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn p2pkh(pkh: &[u8]) -> Vec<u8> {
    let mut s = vec![0x76, 0xA9, 0x14];
    s.extend_from_slice(pkh);
    s.push(0x88);
    s.push(0xAC);
    s
}

fn regtest() -> Keychain {
    Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
}

/// The full asset script for a payee pubkey and transfer (the bytes
/// `BuildAssetTransaction` produces, via `p2pkh_asset_transfer`).
fn asset_script(pk: &secp256k1::PublicKey, t: &AssetTransfer) -> Vec<u8> {
    Script::p2pkh_asset_transfer(Hash160::of(&pk.serialize()), t)
        .expect("build asset script")
        .as_bytes()
        .to_vec()
}

fn asset_coin(
    idx: u8,
    prev_script: Vec<u8>,
    asset_id: &str,
    amount: i64,
    unique_id: Option<u64>,
) -> AssetCoin {
    AssetCoin {
        outpoint: OutPoint {
            txid: Txid::from_stored([idx; 32]),
            vout: 0,
        },
        prev_script,
        asset_id: asset_id.to_string(),
        is_unique: unique_id.is_some(),
        unique_id,
        amount,
        status: TxStatus::Confirmed,
        flags: FLAG_ASSET,
    }
}

/// The caller's resolved metadata (spec 06 §6.8) for the two test assets.
fn meta(decimals: u8) -> BTreeMap<String, AssetMeta> {
    let mut m = BTreeMap::new();
    m.insert(
        ASSET_ID.to_string(),
        AssetMeta {
            name: "TEST".into(),
            decimals,
            unique: false,
        },
    );
    m.insert(
        UNIQ_ID.to_string(),
        AssetMeta {
            name: "UNIQ".into(),
            decimals,
            unique: true,
        },
    );
    m
}

// ── the Core-recorded vector ────────────────────────────────────────────────

#[test]
fn vector_asset_scripts_rebuild_byte_for_byte() {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(VEC).expect("read vector")).expect("json");
    assert_eq!(v["parsed"]["n_version"].as_u64(), Some(2));
    assert_eq!(v["parsed"]["n_type"].as_u64(), Some(0));
    let amounts = [150_000_000i64, 9_850_000_000]; // 1.5 sent, 98.5 change
    let vout = v["parsed"]["vout"].as_array().expect("vout");
    let mut seen = 0usize;
    for (i, out) in vout.iter().enumerate() {
        let spk = hex_decode(out["script_pub_key"].as_str().expect("script"));
        let sc = Script::new(spk.clone());
        if !sc.is_asset_script() {
            // The RTM change output of the recorded tx.
            assert_eq!(i, 2, "only the third output is non-asset");
            assert_eq!(out["value_sat"].as_u64(), Some(9_574_165));
            continue;
        }
        assert_eq!(
            out["value_sat"].as_u64(),
            Some(0),
            "asset out {i} carries 0 RTM"
        );
        assert_eq!(
            spk[26], 0x4c,
            "recorded push is PUSHDATA1 (RTM opcode shift)"
        );
        let t = sc.asset_transfer().expect("parse");
        assert_eq!(t.asset_id, ASSET_ID);
        assert!(!t.is_unique);
        assert_eq!(t.amount, amounts[seen], "out {i} amount");
        seen += 1;
        // Rebuild from the payee hash (the P2PKH prefix) + the parsed
        // transfer: the bytes must be identical to Core's.
        let pkh = Hash160::from_stored(spk[3..23].try_into().expect("20 bytes"));
        let rebuilt = Script::p2pkh_asset_transfer(pkh, &t)
            .expect("rebuild")
            .as_bytes()
            .to_vec();
        assert_eq!(rebuilt, spk, "out {i}: rebuild differs from Core");
    }
    assert_eq!(seen, 2, "two asset outputs in the vector");
}

// ── selection (spec 06 §3.6) ────────────────────────────────────────────────

#[test]
fn select_asset_fungible_largest_first_with_change() {
    let kc = regtest();
    let a = asset_coin(
        1,
        asset_script(
            &kc.pubkey_at(0, false, 0).expect("k0"),
            &AssetTransfer {
                asset_id: ASSET_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 100 * COIN,
            },
        ),
        ASSET_ID,
        100 * COIN,
        None,
    );
    let b = asset_coin(
        2,
        asset_script(
            &kc.pubkey_at(0, false, 1).expect("k1"),
            &AssetTransfer {
                asset_id: ASSET_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 985 * COIN / 10,
            },
        ),
        ASSET_ID,
        985 * COIN / 10,
        None,
    );
    // A foreign asset's coins are never candidates.
    let other = asset_coin(
        3,
        asset_script(
            &kc.pubkey_at(0, false, 2).expect("k2"),
            &AssetTransfer {
                asset_id: UNIQ_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 500 * COIN,
            },
        ),
        UNIQ_ID,
        500 * COIN,
        None,
    );
    let sel = select_asset(
        &[a.clone(), b.clone(), other.clone()],
        ASSET_ID,
        150_000_000,
        Some(0),
    )
    .expect("select");
    assert_eq!(sel.coins.len(), 1, "largest-first stops at the first cover");
    assert_eq!(sel.coins[0].outpoint.txid, a.outpoint.txid);
    assert_eq!(sel.inputs_amount, 100 * COIN);
    assert_eq!(
        sel.change_amount,
        985 * COIN / 10,
        "surplus is asset change"
    );
    assert_eq!(sel.change_index, Some(0));

    // Exact sum without change (no surplus → no change index).
    let sel2 = select_asset(&[a, b], ASSET_ID, 100 * COIN, Some(0)).expect("exact select");
    assert_eq!(sel2.change_amount, 0);
    assert_eq!(sel2.change_index, None);
}

#[test]
fn select_asset_fungible_errors() {
    let kc = regtest();
    let a = asset_coin(
        1,
        asset_script(
            &kc.pubkey_at(0, false, 0).expect("k0"),
            &AssetTransfer {
                asset_id: ASSET_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 100 * COIN,
            },
        ),
        ASSET_ID,
        100 * COIN,
        None,
    );

    assert!(
        matches!(
            select_asset(std::slice::from_ref(&a), UNIQ_ID, COIN, Some(0)),
            Err(SelectError::NoCoins { .. }),
        ),
        "no coins of the asked id"
    );
    assert!(
        matches!(
            select_asset(std::slice::from_ref(&a), ASSET_ID, 101 * COIN, Some(0)),
            Err(SelectError::AssetInsufficient { .. }),
        ),
        "balance cannot cover the target"
    );
    assert!(
        matches!(
            select_asset(std::slice::from_ref(&a), ASSET_ID, 50 * COIN, None),
            Err(SelectError::OvershootWithoutChange { .. }),
        ),
        "a surplus with nowhere to go is refused"
    );
    assert!(
        matches!(
            select_asset(std::slice::from_ref(&a), ASSET_ID, 0, Some(0)),
            Err(SelectError::InvalidTarget { .. }),
        ),
        "zero (or negative) targets are refused"
    );
    assert!(matches!(
        select_asset(&[], ASSET_ID, COIN, Some(0)),
        Err(SelectError::NoCoins { .. })
    ));
}

#[test]
fn select_asset_unique_exact_match_only() {
    let kc = regtest();
    let uniq = |idx: u8, key: u32, ids: u64, first: u64| {
        asset_coin(
            idx,
            asset_script(
                &kc.pubkey_at(0, false, key).expect("k"),
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: true,
                    unique_id: Some(first),
                    amount: ids as i64 * COIN,
                },
            ),
            UNIQ_ID,
            ids as i64 * COIN,
            Some(first),
        )
    };
    let one = uniq(1, 0, 1, 10);
    let three = uniq(2, 1, 3, 20);
    let five = uniq(3, 2, 5, 40);

    // One id, from the one-id coin (a 3-id coin can never satisfy a 1-id
    // target — a range is not split).
    let sel = select_asset(
        &[one.clone(), three.clone(), five.clone()],
        UNIQ_ID,
        COIN,
        Some(0),
    )
    .expect("one");
    assert_eq!(sel.coins.len(), 1);
    assert_eq!(sel.coins[0].unique_id, Some(10));
    assert_eq!(sel.coins[0].unique_count(), 1);
    assert_eq!(sel.change_amount, 0, "unique sends are exact — no change");
    assert_eq!(sel.change_index, None);

    // Two coins combine: 3 + 5.
    let sel2 = select_asset(&[three.clone(), five.clone()], UNIQ_ID, 8 * COIN, Some(0)).expect("8");
    assert_eq!(sel2.coins.len(), 2);
    assert_eq!(sel2.inputs_amount, 8 * COIN);

    // 4 ids is not a whole-coin sum of these coins.
    assert!(matches!(
        select_asset(&[three, five], UNIQ_ID, 4 * COIN, Some(0)),
        Err(SelectError::UniqueInsufficient { .. }),
    ));
    assert!(
        matches!(
            select_asset(&[one], UNIQ_ID, COIN / 2, Some(0)),
            Err(SelectError::InvalidTarget { .. }),
        ),
        "a target that is not a whole number of ids is refused"
    );
}

// ── P6-V36: asset selection holds to what the wallet has (028, C, D) ───────

/// A unique coin of `UNIQ_ID` holding `[first, first + ids)` (selection
/// never reads the script).
fn uniq_coin(idx: u8, first: u64, ids: u64) -> AssetCoin {
    asset_coin(idx, Vec::new(), UNIQ_ID, ids as i64 * COIN, Some(first))
}

/// Finding 028: a count far beyond the holdings is refused at once. The old
/// code sized its subset-sum table by the request (10^9 ids, about 16 GB:
/// an allocation abort) before it looked at what the wallet holds.
#[test]
fn unique_count_beyond_the_holdings_is_refused_at_once() {
    let one = uniq_coin(1, 7, 1);
    let e = select_asset(&[one], UNIQ_ID, 1_000_000_000 * COIN, Some(0)).unwrap_err();
    assert_eq!(
        e,
        SelectError::UniqueInsufficient {
            asset_id: UNIQ_ID.into(),
            target: 1_000_000_000,
            available: 1,
        },
        "both numbers are ids"
    );
}

/// Addendum C: the "insufficient" error reports both sides in ids (the old
/// one put the target in base units, 400,000,000, beside an id count of 8).
#[test]
fn unique_insufficient_reports_both_sides_in_ids() {
    let coins = [uniq_coin(1, 20, 3), uniq_coin(2, 40, 5)];
    let e = select_asset(&coins, UNIQ_ID, 4 * COIN, Some(0)).unwrap_err();
    assert_eq!(
        e,
        SelectError::UniqueInsufficient {
            asset_id: UNIQ_ID.into(),
            target: 4,
            available: 8,
        }
    );
    assert_eq!(
        e.to_string(),
        format!("no exact unique-id match for {UNIQ_ID}: need 4 ids, 8 held")
    );
}

/// Brute force: does any subset of `counts` add up to exactly `need`?
fn subset_sums_to(counts: &[u64], need: u64) -> bool {
    (0u32..(1 << counts.len())).any(|mask| {
        counts
            .iter()
            .enumerate()
            .filter(|(i, _)| (mask >> i) & 1 == 1)
            .map(|(_, c)| c)
            .sum::<u64>()
            == need
    })
}

proptest! {
    /// Finding 028's property: for random holdings and targets (mostly up to
    /// what the wallet holds), the exact-id selection succeeds exactly when
    /// a brute-force subset sum finds a match, a success spends whole coins
    /// whose ids add up to the target, and a refusal reports both sides in
    /// ids.
    #[test]
    fn unique_selection_matches_a_brute_force_subset_sum(
        counts in prop::collection::vec(1u64..=12, 1..=9),
        pick in 0u64..=500,
    ) {
        let mut first = 0u64;
        let coins: Vec<AssetCoin> = counts
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let c = uniq_coin(i as u8 + 1, first, n);
                first += n + 3; // gaps: no two ranges touch
                c
            })
            .collect();
        let available: u64 = counts.iter().sum();
        let need = 1 + pick % (available + 2); // 1..=available + 2
        match select_asset(&coins, UNIQ_ID, need as i64 * COIN, Some(0)) {
            Ok(sel) => {
                prop_assert!(subset_sums_to(&counts, need), "no subset sums to {}", need);
                prop_assert_eq!(sel.inputs_amount, need as i64 * COIN);
                prop_assert_eq!(sel.change_amount, 0);
                prop_assert_eq!(sel.change_index, None);
                let mut starts = BTreeSet::new();
                for c in &sel.coins {
                    prop_assert!(coins.contains(c), "a coin the wallet does not hold");
                    prop_assert!(starts.insert(c.unique_id), "a coin taken twice");
                }
                prop_assert_eq!(
                    sel.coins.iter().map(AssetCoin::unique_count).sum::<i64>(),
                    need as i64
                );
            }
            Err(e) => {
                prop_assert!(!subset_sums_to(&counts, need), "a subset exists, refused: {}", e);
                prop_assert_eq!(
                    e,
                    SelectError::UniqueInsufficient {
                        asset_id: UNIQ_ID.into(),
                        target: need as i64,
                        available: available as i64,
                    }
                );
            }
        }
    }
}

/// Addendum D: an immature or future-locked asset coin is never selected.
/// `AssetCoin::is_selectable` refuses the same flags as `Coin::is_spendable`.
#[test]
fn immature_and_future_locked_asset_coins_are_never_selected() {
    for flag in [FLAG_IMMATURE, FLAG_FUTURE_LOCKED] {
        let mut fungible = asset_coin(1, Vec::new(), ASSET_ID, 10 * COIN, None);
        fungible.flags |= flag;
        assert!(!fungible.is_selectable(), "fungible, flag {flag}");
        assert_eq!(
            select_asset(&[fungible], ASSET_ID, COIN, Some(0)),
            Err(SelectError::NoCoins {
                asset_id: ASSET_ID.into()
            }),
            "fungible, flag {flag}"
        );
        let mut unique = uniq_coin(2, 42, 1);
        unique.flags |= flag;
        assert!(!unique.is_selectable(), "unique, flag {flag}");
        assert_eq!(
            select_asset(std::slice::from_ref(&unique), UNIQ_ID, COIN, Some(0)),
            Err(SelectError::NoCoins {
                asset_id: UNIQ_ID.into()
            }),
            "unique, flag {flag}"
        );
        // Beside a clean coin, the flagged one is passed over.
        let clean = uniq_coin(3, 50, 1);
        let sel =
            select_asset(&[unique, clean.clone()], UNIQ_ID, COIN, Some(0)).expect("the clean coin");
        assert_eq!(sel.coins, vec![clean], "flag {flag}");
    }
}

#[test]
fn combine_unique_ranges_merges_adjacent() {
    // The merge is order-independent (a fixed point over the range set), so
    // compare sorted.
    fn set(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
        v.sort();
        v
    }
    assert_eq!(
        combine_unique_ranges(vec![(5, 7), (7, 9)]),
        vec![(5, 9)],
        "touching ranges merge"
    );
    assert_eq!(
        combine_unique_ranges(vec![(2, 4), (4, 9), (9, 12)]),
        vec![(2, 12)],
        "chains merge to a fixed point"
    );
    assert_eq!(
        set(combine_unique_ranges(vec![(1, 3), (8, 10)])),
        vec![(1, 3), (8, 10)],
        "disjoint ranges stay"
    );
    assert_eq!(combine_unique_ranges(vec![]), Vec::<(u64, u64)>::new());
}

#[test]
fn from_view_lifts_asset_rows_only() {
    let params = Params::REGTEST;
    let pk = regtest().pubkey_at(0, false, 0).expect("leaf");
    let addr = Address::p2pkh(Hash160::of(&pk.serialize())).display(&params);
    let mut row = UtxoView {
        txid: Txid::from_stored([7; 32]),
        vout: 1,
        address: addr,
        amount_sat: 0,
        status: TxStatus::Confirmed,
        height: Some(10),
        is_coinbase: false,
        spent_by: None,
        flags: FLAG_ASSET,
        asset_id: Some(ASSET_ID.to_string()),
        asset_amount: Some(2 * COIN),
        asset_unique_id: None,
    };
    let coin = AssetCoin::from_view(&row, &params).expect("asset row lifts");
    let expected = asset_script(
        &pk,
        &AssetTransfer {
            asset_id: ASSET_ID.into(),
            is_unique: false,
            unique_id: None,
            amount: 2 * COIN,
        },
    );
    assert_eq!(
        coin.prev_script, expected,
        "the rebuilt script is the coin's script"
    );
    assert_eq!(coin.outpoint.vout, 1);
    assert!(coin.is_selectable());

    // A frozen asset coin lifts but is not selectable.
    row.flags |= FLAG_FROZEN;
    let frozen = AssetCoin::from_view(&row, &params).expect("still lifts");
    assert!(!frozen.is_selectable());

    // A plain RTM row is not an asset coin.
    row.flags = 0;
    row.asset_id = None;
    row.asset_amount = None;
    assert!(AssetCoin::from_view(&row, &params).is_none());
}

// ── build_asset end-to-end ──────────────────────────────────────────────────

#[test]
fn fungible_send_with_change_end_to_end() {
    let kc = regtest();
    // 100-asset and 98.5-asset coins (the vector's shape); target 1.5.
    let a = asset_coin(
        1,
        asset_script(
            &kc.pubkey_at(0, false, 0).expect("k0"),
            &AssetTransfer {
                asset_id: ASSET_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 100 * COIN,
            },
        ),
        ASSET_ID,
        100 * COIN,
        None,
    );
    let b = asset_coin(
        2,
        asset_script(
            &kc.pubkey_at(0, false, 1).expect("k1"),
            &AssetTransfer {
                asset_id: ASSET_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 985 * COIN / 10,
            },
        ),
        ASSET_ID,
        985 * COIN / 10,
        None,
    );
    let sel = select_asset(&[a, b], ASSET_ID, 150_000_000, Some(0)).expect("select");
    assert_eq!(sel.coins.len(), 1);
    assert_eq!(sel.change_amount, 985 * COIN / 10);

    // The miner fee comes from a SEPARATE RTM coin (decision 3) — the
    // wallet's RTM selection on one 1-RTM coin.
    let fee_rate = FeeRate::MINIMUM;
    let size = p2pkh_tx_size(2, 3); // 1 asset + 1 RTM input, 3 outputs
    let fee = fee_for_size(fee_rate, size);

    let asset_in = sel.coins[0].clone();
    let inputs = vec![
        SpendInput {
            outpoint: asset_in.outpoint,
            value: 0, // asset coins carry 0 RTM
            prev_script: asset_in.prev_script,
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];

    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    let chg = kc.pubkey_at(0, true, 0).expect("change");
    let outputs = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: 150_000_000,
                },
            ),
        },
        TxOut {
            value: 0,
            script: asset_script(
                &chg,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: sel.change_amount,
                },
            ),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(
                &kc.pubkey_at(0, true, 1).expect("rtm change").serialize(),
            )),
        },
    ];

    let signed = builder::build_asset(&inputs, &outputs, &meta(2), &kc).expect("build_asset");
    assert_eq!(signed.tx.version, 2);
    assert_eq!(signed.tx.tx_type, 0, "a transfer is a normal tx");
    assert_eq!(signed.tx.nlocktime, 0);
    assert_eq!(signed.tx.inputs.len(), 2);
    assert!(
        signed.tx.inputs[0].script_sig.len() > 60,
        "asset input signed"
    );
    assert!(
        signed.tx.inputs[1].script_sig.len() > 60,
        "fee input signed"
    );

    // The local guard B3-2's confirm step uses.
    let prevouts: Vec<PrevOut> = inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    builder::verify_signed(&signed.tx, &prevouts).expect("verify_signed");

    // The RTM side balances: the fee coin funds the fee exactly.
    let rtm_out: u64 = signed.tx.outputs.iter().map(|o| o.value).sum();
    assert_eq!(
        COIN as u64 - rtm_out,
        fee,
        "inputs − outputs is the sized fee"
    );
}

#[test]
fn unique_send_of_one_id_end_to_end() {
    let kc = regtest();
    let t = AssetTransfer {
        asset_id: UNIQ_ID.into(),
        is_unique: true,
        unique_id: Some(42),
        amount: COIN,
    };
    let coin = asset_coin(
        4,
        asset_script(&kc.pubkey_at(0, false, 3).expect("k"), &t),
        UNIQ_ID,
        COIN,
        Some(42),
    );
    let sel = select_asset(std::slice::from_ref(&coin), UNIQ_ID, COIN, Some(0)).expect("select");
    assert_eq!(sel.coins.len(), 1);
    assert_eq!(sel.change_amount, 0);

    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(2, 2)); // 2 inputs, 2 outputs
    let inputs = vec![
        SpendInput {
            outpoint: coin.outpoint,
            value: 0,
            prev_script: coin.prev_script,
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 3,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];
    let dst = kc.pubkey_at(0, false, 6).expect("dst");
    let outputs = vec![
        TxOut {
            value: 0,
            script: asset_script(&dst, &t),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(
                &kc.pubkey_at(0, true, 1).expect("rtm change").serialize(),
            )),
        },
    ];

    let signed = builder::build_asset(&inputs, &outputs, &meta(0), &kc).expect("build_asset");
    assert_eq!(signed.tx.tx_type, 0);

    // The range rule: input [42,43) reappears in the output (the builder
    // accepted the tx, so it did — pin the decoded shape too).
    let out_sc = Script::new(signed.tx.outputs[0].script.clone());
    assert!(out_sc.is_asset_script());
    let out_t = out_sc.asset_transfer().expect("out transfer");
    assert!(out_t.is_unique);
    assert_eq!(out_t.unique_id, Some(42));
    assert_eq!(out_t.amount, COIN);

    let prevouts: Vec<PrevOut> = inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    builder::verify_signed(&signed.tx, &prevouts).expect("verify_signed");
}

// ── the four consensus rules, each refused locally ──────────────────────────

fn asset_inputs_and_rtm_fee(kc: &Keychain, amount: i64) -> (Vec<SpendInput>, u64) {
    let t = AssetTransfer {
        asset_id: ASSET_ID.into(),
        is_unique: false,
        unique_id: None,
        amount,
    };
    let script = asset_script(&kc.pubkey_at(0, false, 0).expect("k0"), &t);
    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(2, 2));
    let inputs = vec![
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([1; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: script,
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];
    (inputs, fee)
}

#[test]
fn asset_output_must_carry_zero_rtm() {
    let kc = regtest();
    let (inputs, fee) = asset_inputs_and_rtm_fee(&kc, COIN);
    let t = AssetTransfer {
        asset_id: ASSET_ID.into(),
        is_unique: false,
        unique_id: None,
        amount: COIN,
    };
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    // Rule 1 violated: the asset output carries RTM.
    let outputs = vec![
        TxOut {
            value: 5,
            script: asset_script(&dst, &t),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &outputs, &meta(2), &kc),
        Err(BuildError::AssetOutputValue { index: 0, value: 5 }),
    ));
}

#[test]
fn sum_rule_enforced_per_asset_id() {
    let kc = regtest();
    // Inputs hold 1 asset.
    let (inputs, fee) = asset_inputs_and_rtm_fee(&kc, COIN);
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    let rtm_change = TxOut {
        value: COIN as u64 - fee,
        script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
    };

    // Outputs sum to less than the inputs (500_000_000 = 5 assets of 0.1? no:
    // just under).
    let under = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: COIN / 2,
                },
            ),
        },
        rtm_change.clone(),
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &under, &meta(2), &kc),
        Err(BuildError::AssetSumMismatch { asset_id, vin, vout }) if asset_id == ASSET_ID && vin == COIN && vout == COIN / 2,
    ));

    // Outputs sum to MORE than the inputs (minting is refused locally).
    let over = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: 2 * COIN,
                },
            ),
        },
        rtm_change,
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &over, &meta(2), &kc),
        Err(BuildError::AssetSumMismatch { .. }),
    ));

    // Two different ids never mix: an output of another id breaks its own sum.
    let foreign = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: COIN,
                },
            ),
        },
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: COIN,
                },
            ),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    // P6-X01 (finding 113): the foreign id here is the fixture's unique
    // asset, moved as a plain transfer — refused by that guard before the
    // sums are compared (inputs of zero, outputs of 1 asset).
    assert!(
        matches!(
            builder::build_asset(&inputs, &foreign, &meta(2), &kc),
            Err(BuildError::UniqueAssetNotMarked { asset_id }) if asset_id == UNIQ_ID,
        ),
        "the foreign id is refused"
    );
}

#[test]
fn bad_decimals_refused() {
    let kc = regtest();
    // 150_000_001 base units is not a multiple of 10^6 (decimals 2).
    let (inputs, fee) = asset_inputs_and_rtm_fee(&kc, 150_000_001);
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    let rtm_change = TxOut {
        value: COIN as u64 - fee,
        script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
    };
    let outputs = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: ASSET_ID.into(),
                    is_unique: false,
                    unique_id: None,
                    amount: 150_000_001,
                },
            ),
        },
        rtm_change,
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &outputs, &meta(2), &kc),
        Err(BuildError::BadDecimals { asset_id, amount, decimals })
            if asset_id == ASSET_ID && amount == 150_000_001 && decimals == 2,
    ));

    // decimals > 8 is invalid no matter the amount.
    assert!(matches!(
        builder::build_asset(
            &asset_inputs_and_rtm_fee(&kc, COIN).0,
            &[
                TxOut {
                    value: 0,
                    script: asset_script(
                        &dst,
                        &AssetTransfer {
                            asset_id: ASSET_ID.into(),
                            is_unique: false,
                            unique_id: None,
                            amount: COIN,
                        }
                    ),
                },
                TxOut {
                    value: COIN as u64 - fee,
                    script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
                },
            ],
            &meta(9),
            &kc,
        ),
        Err(BuildError::BadDecimals { decimals: 9, .. }),
    ));

    // No metadata for the id → the amount cannot be validated.
    let empty: BTreeMap<String, AssetMeta> = BTreeMap::new();
    assert!(matches!(
        builder::build_asset(
            &asset_inputs_and_rtm_fee(&kc, COIN).0,
            &[
                TxOut {
                    value: 0,
                    script: asset_script(
                        &dst,
                        &AssetTransfer {
                            asset_id: ASSET_ID.into(),
                            is_unique: false,
                            unique_id: None,
                            amount: COIN,
                        }
                    ),
                },
                TxOut {
                    value: COIN as u64,
                    script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
                },
            ],
            &empty,
            &kc,
        ),
        Err(BuildError::AssetDecimalsMissing { .. }),
    ));
}

#[test]
fn unique_range_must_reappear_in_outputs() {
    let kc = regtest();
    // Input holds ids [42,44) (2 ids).
    let t = AssetTransfer {
        asset_id: UNIQ_ID.into(),
        is_unique: true,
        unique_id: Some(42),
        amount: 2 * COIN,
    };
    let script = asset_script(&kc.pubkey_at(0, false, 0).expect("k0"), &t);
    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(2, 2));
    let inputs = vec![
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([4; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: script,
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    // The output range is shifted ([43,45)): the sums still match, but the
    // range does not reappear — refused.
    let shifted = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: true,
                    unique_id: Some(43),
                    amount: 2 * COIN,
                },
            ),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &shifted, &meta(0), &kc),
        Err(BuildError::UniqueRangeMismatch { asset_id, start: 42, end: 44 }) if asset_id == UNIQ_ID,
    ));

    // Splitting across two adjacent outputs is fine once combined:
    // [42,43) + [43,44) ≡ [42,44).
    let split = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: true,
                    unique_id: Some(42),
                    amount: COIN,
                },
            ),
        },
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: true,
                    unique_id: Some(43),
                    amount: COIN,
                },
            ),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    builder::build_asset(&inputs, &split, &meta(0), &kc).expect("combined ranges match");
}

#[test]
fn adjacent_input_coins_combine_into_one_output() {
    // P4F-3 (Fable 005): the inputs hold TWO adjacent unique coins, [42,43)
    // and [43,44). Core combines both sides before comparing
    // (checkAssetsOutputs), so the single combined output [42,44) is legal —
    // and draft_asset_send emits exactly that shape (one output per
    // combined run). The old rule 3 compared the RAW input ranges against
    // the combined output and refused [42,43) here.
    let kc = regtest();
    let a = AssetTransfer {
        asset_id: UNIQ_ID.into(),
        is_unique: true,
        unique_id: Some(42),
        amount: COIN,
    };
    let b = AssetTransfer {
        asset_id: UNIQ_ID.into(),
        is_unique: true,
        unique_id: Some(43),
        amount: COIN,
    };
    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(3, 2));
    let inputs = vec![
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([4; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: asset_script(&kc.pubkey_at(0, false, 0).expect("k0"), &a),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([5; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: asset_script(&kc.pubkey_at(0, false, 1).expect("k1"), &b),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 1,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    // ONE output carrying the combined range [42,44) (2 ids): the exact
    // shape draft_asset_send builds for these two selected coins.
    let combined = vec![
        TxOut {
            value: 0,
            script: asset_script(
                &dst,
                &AssetTransfer {
                    asset_id: UNIQ_ID.into(),
                    is_unique: true,
                    unique_id: Some(42),
                    amount: 2 * COIN,
                },
            ),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    builder::build_asset(&inputs, &combined, &meta(0), &kc)
        .expect("combined input ranges match the combined output range");
}

#[test]
fn key_must_spend_the_asset_prefix() {
    let kc = regtest();
    // A key that does NOT hash to the prefix is refused.
    let t = AssetTransfer {
        asset_id: ASSET_ID.into(),
        is_unique: false,
        unique_id: None,
        amount: COIN,
    };
    let script = asset_script(&kc.pubkey_at(0, false, 0).expect("k0"), &t);
    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(2, 2));
    let inputs = vec![
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([1; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: script.clone(),
            // index 7's key does not spend index 0's script.
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 7,
            }),
        },
        SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([9; 32]),
                vout: 0,
            },
            value: COIN as u64,
            prev_script: p2pkh(&hash160(
                &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
            )),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 2,
            }),
        },
    ];
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    let outputs = vec![
        TxOut {
            value: 0,
            script: asset_script(&dst, &t),
        },
        TxOut {
            value: COIN as u64 - fee,
            script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
        },
    ];
    assert!(matches!(
        builder::build_asset(&inputs, &outputs, &meta(2), &kc),
        Err(BuildError::KeyDoesNotMatchScript { index: 0, .. }),
    ));

    // A non-P2PKH payee prefix on an asset script cannot be spent by any key.
    let mut bad_prefix = script.clone();
    bad_prefix[0] = 0x6a; // break OP_DUP → not a P2PKH frame
    let bad = SpendInput {
        outpoint: OutPoint {
            txid: Txid::from_stored([1; 32]),
            vout: 0,
        },
        value: 0,
        prev_script: bad_prefix,
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 0,
        }),
    };
    assert!(matches!(
        builder::build_asset(&[bad, inputs[1].clone()], &outputs, &meta(2), &kc),
        Err(BuildError::NotP2pkhOrAsset(0)),
    ));
}

// ── P6-V32 (finding 071): the asset rules hold both ways ────────────────────

/// One asset input per transfer (all on key 0/0/0) plus one 1-RTM fee coin.
fn v32_inputs(kc: &Keychain, transfers: &[AssetTransfer]) -> Vec<SpendInput> {
    let pk = kc.pubkey_at(0, false, 0).expect("k0");
    let key0 = KeySource::KeyPath(KeyPath {
        account: 0,
        internal: false,
        index: 0,
    });
    let mut inputs: Vec<SpendInput> = transfers
        .iter()
        .enumerate()
        .map(|(i, t)| SpendInput {
            outpoint: OutPoint {
                txid: Txid::from_stored([0x70 + i as u8; 32]),
                vout: 0,
            },
            value: 0,
            prev_script: asset_script(&pk, t),
            key_source: key0,
        })
        .collect();
    inputs.push(SpendInput {
        outpoint: OutPoint {
            txid: Txid::from_stored([0x6F; 32]),
            vout: 0,
        },
        value: COIN as u64,
        prev_script: p2pkh(&hash160(
            &kc.pubkey_at(0, false, 2).expect("fee k").serialize(),
        )),
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 2,
        }),
    });
    inputs
}

/// One asset output per transfer (to key 0/0/5) plus the RTM change.
fn v32_outputs(kc: &Keychain, transfers: &[AssetTransfer]) -> Vec<TxOut> {
    let dst = kc.pubkey_at(0, false, 5).expect("dst");
    let fee = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(3, 4));
    let mut outputs: Vec<TxOut> = transfers
        .iter()
        .map(|t| TxOut {
            value: 0,
            script: asset_script(&dst, t),
        })
        .collect();
    outputs.push(TxOut {
        value: COIN as u64 - fee,
        script: p2pkh(&hash160(&kc.pubkey_at(0, true, 1).expect("c").serialize())),
    });
    outputs
}

fn uniq(asset_id: &str, id: u64, units: i64) -> AssetTransfer {
    AssetTransfer {
        asset_id: asset_id.into(),
        is_unique: true,
        unique_id: Some(id),
        amount: units * COIN,
    }
}

fn fungible(asset_id: &str, amount: i64) -> AssetTransfer {
    AssetTransfer {
        asset_id: asset_id.into(),
        is_unique: false,
        unique_id: None,
        amount,
    }
}

/// Gemini's vector (finding 071): one input `(A, unique, id 1, 1 unit)`
/// against `(A, unique, id 1, 1)`, `(A, unique, id 99, 1)` and `(A, not
/// unique, −1 unit)`. The sums balance (1 = 1 + 1 − 1) and the input range
/// reappears, so the old builder signed it. Refused: the −1 is not a
/// positive amount (and id 99 was never spent).
#[test]
fn gemini_unique_vector_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[uniq(UNIQ_ID, 1, 1)]);
    let outputs = v32_outputs(
        &kc,
        &[
            uniq(UNIQ_ID, 1, 1),
            uniq(UNIQ_ID, 99, 1),
            fungible(UNIQ_ID, -COIN),
        ],
    );
    let r = builder::build_asset(&inputs, &outputs, &meta(0), &kc);
    assert!(
        matches!(r, Err(BuildError::AssetAmountNotPositive { ref asset_id, amount }) if asset_id == UNIQ_ID && amount == -COIN),
        "{r:?}"
    );
}

/// A zero-amount transfer balances any sum; refused.
#[test]
fn zero_amount_transfer_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[fungible(ASSET_ID, 25 * COIN)]);
    let outputs = v32_outputs(&kc, &[fungible(ASSET_ID, 25 * COIN), fungible(ASSET_ID, 0)]);
    let r = builder::build_asset(&inputs, &outputs, &meta(2), &kc);
    assert!(
        matches!(r, Err(BuildError::AssetAmountNotPositive { amount: 0, .. })),
        "{r:?}"
    );
}

/// Sums that overflow `i64` are a typed error, not a wrap (or a debug
/// panic).
#[test]
fn overflowing_asset_sum_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[fungible(ASSET_ID, 25 * COIN)]);
    let outputs = v32_outputs(
        &kc,
        &[fungible(ASSET_ID, i64::MAX), fungible(ASSET_ID, i64::MAX)],
    );
    let r = builder::build_asset(&inputs, &outputs, &meta(8), &kc);
    assert!(
        matches!(r, Err(BuildError::AssetSumOverflow { ref asset_id }) if asset_id == ASSET_ID),
        "{r:?}"
    );
}

/// The ranges are compared both ways: an output range no input spent is
/// refused, even when the sums balance (here a fungible unit of the same
/// asset id pays for the extra unique unit).
#[test]
fn output_range_not_spent_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[uniq(UNIQ_ID, 42, 1), fungible(UNIQ_ID, COIN)]);
    let outputs = v32_outputs(&kc, &[uniq(UNIQ_ID, 42, 1), uniq(UNIQ_ID, 99, 1)]);
    let r = builder::build_asset(&inputs, &outputs, &meta(0), &kc);
    // P6-X01 (finding 113): the fungible unit of a unique asset is now
    // refused first, so this vector never reaches the range comparison.
    assert!(
        matches!(r, Err(BuildError::UniqueAssetNotMarked { ref asset_id }) if asset_id == UNIQ_ID),
        "{r:?}"
    );
}

/// A unique transfer of an asset whose metadata says "not unique".
#[test]
fn unique_transfer_of_a_non_unique_asset_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[uniq(ASSET_ID, 5, 1)]);
    let outputs = v32_outputs(&kc, &[uniq(ASSET_ID, 5, 1)]);
    let r = builder::build_asset(&inputs, &outputs, &meta(0), &kc);
    assert!(
        matches!(r, Err(BuildError::NotUniqueAsset { ref asset_id }) if asset_id == ASSET_ID),
        "{r:?}"
    );
}

/// The same shapes, valid, still build (no false refusal): a unique id
/// moved whole, and a fungible split.
#[test]
fn valid_asset_shapes_still_build() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[uniq(UNIQ_ID, 42, 2)]);
    let outputs = v32_outputs(&kc, &[uniq(UNIQ_ID, 42, 1), uniq(UNIQ_ID, 43, 1)]);
    builder::build_asset(&inputs, &outputs, &meta(0), &kc).expect("unique split");
    let inputs = v32_inputs(&kc, &[fungible(ASSET_ID, 25 * COIN)]);
    let outputs = v32_outputs(
        &kc,
        &[fungible(ASSET_ID, 5 * COIN), fungible(ASSET_ID, 20 * COIN)],
    );
    builder::build_asset(&inputs, &outputs, &meta(2), &kc).expect("fungible split");
}

// ── P6-X01 (closing-review finding 113): the last guards before signing ──

/// A unique asset moved as a plain (fungible) transfer: the sums balance
/// and no range is involved, so the old builder signed it.
#[test]
fn p6_x01_unique_asset_moved_as_fungible_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[fungible(UNIQ_ID, COIN)]);
    let outputs = v32_outputs(&kc, &[fungible(UNIQ_ID, COIN)]);
    let r = builder::build_asset(&inputs, &outputs, &meta(0), &kc);
    assert!(
        matches!(r, Err(BuildError::UniqueAssetNotMarked { ref asset_id }) if asset_id == UNIQ_ID),
        "{r:?}"
    );
}

/// A unique range that runs past `u64::MAX` is a typed refusal. The old
/// code clamped the end, so `[MAX, MAX)` matched itself and was signed.
#[test]
fn p6_x01_unique_range_past_u64_max_is_refused() {
    let kc = regtest();
    let inputs = v32_inputs(&kc, &[uniq(UNIQ_ID, u64::MAX, 1)]);
    let outputs = v32_outputs(&kc, &[uniq(UNIQ_ID, u64::MAX, 1)]);
    let r = builder::build_asset(&inputs, &outputs, &meta(0), &kc);
    assert!(
        matches!(r, Err(BuildError::UniqueRangeOverflow { ref asset_id }) if asset_id == UNIQ_ID),
        "{r:?}"
    );
    // The last id that fits still builds.
    let inputs = v32_inputs(&kc, &[uniq(UNIQ_ID, u64::MAX - 1, 1)]);
    let outputs = v32_outputs(&kc, &[uniq(UNIQ_ID, u64::MAX - 1, 1)]);
    builder::build_asset(&inputs, &outputs, &meta(0), &kc).expect("the last id that fits");
}
