//! Type-7 future regtest vector with a real (non-zero) futures fee (P4-B1-1V;
//! spec 05 §3.5).
//!
//! `test-vectors/futures/type7_future_fee.json` records a Core-built type-7
//! future captured live on regtest (develop@458a069) with
//! `SPORK_22_SPECIAL_TX_FEE = 25700`, so the `CFutureTx` `fee` field is the
//! live spork-22 value (`getFutureFees() = sporkValue & 0xff` = 100 whole RTM)
//! rather than the 0 of the inactive-futures `tx/type7_future.json`. The
//! input − output difference covers `fee × COIN` (the special fee) **plus** a
//! real miner fee (`checkSpecialTxFee`, `src/consensus/tx_verify.cpp:44-70`).
//!
//! These tests confirm, against a fee-100 tx, the numbers B1-1 (P4-B1-1)
//! derived from the fee-0 vector: the fixed 84-byte `CFutureTx` layout, the
//! `CalcTxInputsHash` replay, Core's signature verifying against our
//! `legacy_sighash`, the `inputs − outputs = fee × COIN + miner fee` split,
//! and the `p2pkh_tx_size` (+ payload + varint) size estimate being within one
//! byte per input of the real size.

#![allow(clippy::expect_used, clippy::unwrap_used)] // vector tests panic on mismatch (clippy.toml intent)

use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::tx::{FutureTx, RawTx, Txid, inputs_hash};
use rl_wallet::builder::{self, FutureParams, PrevOut};
use rl_wallet::coinselect::{self, p2pkh_tx_size};

/// One RTM in satoshi.
const COIN: u64 = 100_000_000;
/// Serialized `CFutureTx` (spec 05 §3.5): 84 bytes.
const PAYLOAD: usize = 84;

const VEC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/futures/type7_future_fee.json"
);

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd-length hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

/// The recorded Core tx, decoded, plus its raw bytes (for the size check).
fn recorded() -> (serde_json::Value, RawTx, Vec<u8>) {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(VEC).expect("read vector")).expect("json");
    let raw = hex_decode(v["raw_hex"].as_str().expect("raw_hex"));
    let mut d = Decoder::new(&raw);
    let tx = RawTx::decode(&mut d).expect("decode recorded tx");
    assert!(d.is_finished(), "trailing bytes after decode");
    (v, tx, raw)
}

// ── the Core-recorded fee-100 vector ────────────────────────────────────────

#[test]
fn fee_vector_decodes_v3_type7_with_live_fee() {
    let (v, tx, _raw) = recorded();
    // The special-tx header.
    assert_eq!(tx.version, 3, "nVersion must be 3");
    assert_eq!(tx.tx_type, 7, "nType must be 7 (Future)");
    // `sendtoaddress` builds via CreateTransaction, which sets
    // `nLockTime = height` (the tip at creation) for a future as fee-sniping
    // discouragement (wallet.cpp:4310) — unlike the fee-0 vector captured via
    // `createrawtransaction`, which left it 0.
    assert!(tx.nlocktime > 0, "the wallet sets nLockTime for futures");

    // The payload decodes to the live spork-22 fee (100 whole RTM) and the
    // trigger pair from the `sendtoaddress` options.
    let f = FutureTx::decode(&mut Decoder::new(&tx.extra_payload)).expect("payload decode");
    assert_eq!(f.version, 1);
    assert_eq!(f.maturity, 10, "recorded future_maturity");
    assert_eq!(f.lock_time, -1, "recorded future_locktime (-1 disables)");
    assert_eq!(
        f.lock_output_index, 0,
        "wallet pins lockOutputIndex to 0 (wallet.cpp:4266)"
    );
    assert_eq!(f.fee, 100, "live spork-22 futures fee (25700 & 0xff)");
    assert!(!f.updatable_by_destination);
    assert_eq!(f.ex_chain_type, 0);
    assert!(f.external_payout_script.is_empty());
    assert_eq!(f.external_txid, Txid::ZERO);
    assert_eq!(f.external_confirmations, 0);

    // The recorded JSON agrees with the decoded payload.
    assert_eq!(v["future"]["fee"].as_u64(), Some(100));
    assert_eq!(v["future"]["maturity"].as_i64(), Some(10));
    assert_eq!(v["future"]["lock_time"].as_i64(), Some(-1));
    assert_eq!(v["future"]["lock_output_index"].as_u64(), Some(0));
    assert_eq!(v["fee_split"]["special"].as_u64(), Some(100 * COIN));
}

#[test]
fn payload_is_byte_identical_and_inputs_hash_replays() {
    let (v, tx, _raw) = recorded();
    let loi = v["future"]["lock_output_index"]
        .as_u64()
        .expect("lock_output_index") as u16;
    let params = FutureParams {
        maturity: 10,
        lock_time: -1,
        fee: 100,
    };

    // `future_payload(fee 100, maturity 10, lock_time -1, the lock index, vins)`
    // reproduces Core's payload byte-for-byte.
    let payload = builder::future_payload(&params, loi, &tx.inputs).expect("payload");
    assert_eq!(
        payload.len(),
        PAYLOAD,
        "CFutureTx is a fixed 84-byte layout"
    );
    assert_eq!(
        payload, tx.extra_payload,
        "future_payload differs from Core's bytes"
    );

    // `inputsHash` replays from the recorded vins. The recorded string is
    // display order (Core prints uint256 reversed); `inputs_hash` holds Core's
    // internal (wire) bytes — compare through the display conversion only
    // (AGENTS.md rule 7).
    let recorded_ih =
        Txid::from_display_hex(v["future"]["inputs_hash"].as_str().expect("inputs_hash"))
            .expect("display hex");
    assert_eq!(
        inputs_hash(&tx.inputs),
        recorded_ih,
        "inputsHash does not replay"
    );
    let f = FutureTx::decode(&mut Decoder::new(&tx.extra_payload)).expect("payload decode");
    assert_eq!(
        f.inputs_hash,
        inputs_hash(&tx.inputs),
        "payload inputsHash field"
    );
}

#[test]
fn core_signature_verifies_with_the_real_fee() {
    let (v, tx, _raw) = recorded();
    // Each recorded prevout is a P2PKH script (the regtest faucet wallet);
    // `verify_signed` re-derives the legacy sighash (which folds in
    // `vExtraPayload`) and checks the pushed pubkey spends its prevout.
    let prevouts: Vec<PrevOut> = v["prevouts"]
        .as_array()
        .expect("prevouts")
        .iter()
        .map(|p| PrevOut {
            value: p["value"].as_u64().expect("value"),
            script: hex_decode(p["script_pubkey"].as_str().expect("script_pubkey")),
        })
        .collect();
    assert_eq!(prevouts.len(), tx.inputs.len(), "one prevout per vin");
    builder::verify_signed(&tx, &prevouts)
        .expect("Core's signature must verify against our legacy_sighash");
}

#[test]
fn inputs_minus_outputs_covers_special_plus_miner() {
    let (v, tx, _raw) = recorded();
    let total_in: u64 = v["prevouts"]
        .as_array()
        .expect("prevouts")
        .iter()
        .map(|p| p["value"].as_u64().expect("value"))
        .sum();
    let total_out: u64 = tx.outputs.iter().map(|o| o.value).sum();

    // §3.5 fee split: inputs − outputs covers the special fee (fee × COIN)
    // PLUS the miner fee — checkSpecialTxFee's exact requirement (the remainder
    // must be ≥ 0).
    let special = 100 * COIN;
    let miner = v["fee_split"]["miner"].as_u64().expect("miner");
    assert_eq!(v["fee_split"]["special"].as_u64(), Some(special));
    // checkSpecialTxFee: the remainder (inputs − outputs − special) must be
    // ≥ 0, and it is exactly the miner fee.
    let remainder = total_in as i64 - total_out as i64 - special as i64;
    assert!(
        remainder >= 0,
        "special fee not covered (checkSpecialTxFee)"
    );
    assert_eq!(
        remainder as u64, miner,
        "inputs − outputs − special must equal the recorded miner fee"
    );
}

#[test]
fn size_estimate_within_one_byte_per_input() {
    let (_v, tx, raw) = recorded();
    // B1-1's size model: P2PKH per-input/per-output constants + the 84-byte
    // payload and its varint prefix (PLAN §6.5).
    let k = tx.inputs.len();
    let n = tx.outputs.len();
    let est = p2pkh_tx_size(k, n) + PAYLOAD + coinselect::compact_prefix_len(PAYLOAD);
    let actual = raw.len();
    let diff = (actual as i64 - est as i64).abs();
    assert!(
        diff <= k as i64,
        "size estimate off by {} bytes for {} inputs (estimate {} vs actual {})",
        diff,
        k,
        est,
        actual
    );
}
