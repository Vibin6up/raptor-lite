//! Type-7 future builder tests (P4-B1-1; spec 05 §3.5, §6.7).
//!
//! The byte-exact reference is the Core-recorded
//! `test-vectors/tx/type7_future.json` (develop@458a069; captured with
//! futures inactive, so the recorded special fee is 0): decoded, our
//! `FutureTx` fields must match the recorded payload byte-for-byte, the
//! payload `inputsHash` must replay from the recorded vins, and the
//! recorded Core signature must verify against our `legacy_sighash`
//! (which folds in `vExtraPayload` — decision 3).
//!
//! The new builder surface is exercised end-to-end: `build_future`
//! (`nVersion 3`, `nType 7`, the 84-byte `CFutureTx` payload), the pure
//! `future_payload` encoder, and `select_future` (the miner fee sized on
//! the full tx including the payload bytes — decision 2, §3.5).

#![allow(clippy::expect_used, clippy::unwrap_used)] // vector tests panic on mismatch (clippy.toml intent)

use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::hash160;
use rl_primitives::network::Params;
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxOut, Txid, inputs_hash};
use rl_wallet::builder::{self, BuildError, FutureParams, KeyPath, KeySource, PrevOut, SpendInput};
use rl_wallet::coinselect::{
    self, Coin, FeeRate, SelectError, fee_for_size, p2pkh_tx_size, select, select_future,
};
use rl_wallet::keys::Keychain;
use rl_wallet::ledger::TxStatus;

/// One RTM in satoshi.
const COIN: u64 = 100_000_000;

const VEC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/tx/type7_future.json"
);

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

/// The recorded Core tx, decoded.
fn recorded_tx() -> (serde_json::Value, RawTx) {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(VEC).expect("read vector")).expect("json");
    let raw = hex_decode(v["raw_hex"].as_str().expect("raw_hex"));
    let mut d = Decoder::new(&raw);
    let tx = RawTx::decode(&mut d).expect("decode recorded tx");
    assert!(d.is_finished(), "trailing bytes after decode");
    (v, tx)
}

fn coin(i: u8, amount: u64) -> Coin {
    Coin {
        outpoint: OutPoint {
            txid: Txid::from_stored([i; 32]),
            vout: 0,
        },
        amount_sat: amount,
        status: TxStatus::Confirmed,
        flags: 0,
        input_size: rl_wallet::coinselect::INPUT_SIZE_P2PKH,
    }
}

fn regtest() -> Keychain {
    Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
}

// ── the Core-recorded vector (tests a–d) ────────────────────────────────────

#[test]
fn type7_vector_decodes_with_core_payload() {
    let (v, tx) = recorded_tx();
    // The special-tx header.
    assert_eq!(tx.version, 3, "nVersion must be 3 (Core SendMoney)");
    assert_eq!(tx.tx_type, 7, "nType must be 7 (Future)");
    assert_eq!(tx.nlocktime, 0);

    // The payload on the wire is byte-identical to the recorded hex.
    let recorded = hex_decode(
        v["parsed"]["extra_payload"]
            .as_str()
            .expect("extra_payload"),
    );
    assert_eq!(tx.extra_payload, recorded, "payload bytes differ from Core");

    // Every recorded field of the CFutureTx payload.
    let f = FutureTx::decode(&mut Decoder::new(&tx.extra_payload)).expect("payload decode");
    assert_eq!(f.version, 1);
    assert_eq!(f.maturity, 10, "recorded future_maturity");
    assert_eq!(f.lock_time, -1, "recorded future_locktime (-1 disables)");
    assert_eq!(f.lock_output_index, 0);
    assert_eq!(f.fee, 0, "recorded with futures inactive (no spork 22)");
    assert!(!f.updatable_by_destination);
    assert_eq!(f.ex_chain_type, 0);
    assert!(f.external_payout_script.is_empty());
    assert_eq!(f.external_txid, Txid::ZERO);
    assert_eq!(f.external_confirmations, 0);
}

#[test]
fn type7_vector_inputs_hash_replays() {
    let (v, tx) = recorded_tx();
    // The recorded inputs_hash is display order (Core prints uint256
    // reversed); inputs_hash holds Core's internal (wire) bytes — compare
    // through the display conversion only (AGENTS.md rule 7).
    let recorded = Txid::from_display_hex(v["inputs_hash"].as_str().expect("inputs_hash"))
        .expect("display hex");
    assert_eq!(
        inputs_hash(&tx.inputs),
        recorded,
        "inputsHash does not replay"
    );
}

#[test]
fn future_payload_reproduces_core_bytes() {
    let (v, tx) = recorded_tx();
    let params = FutureParams {
        maturity: 10,
        lock_time: -1,
        fee: 0,
    };
    let payload = builder::future_payload(&params, 0, &tx.inputs).expect("encode");
    assert_eq!(payload.len(), 84, "CFutureTx is a fixed 84-byte layout");
    assert_eq!(
        payload,
        hex_decode(
            v["parsed"]["extra_payload"]
                .as_str()
                .expect("extra_payload")
        ),
        "our payload is not byte-identical to Core's"
    );
}

#[test]
fn core_signature_verifies_on_replayed_type7() {
    let (_v, tx) = recorded_tx();
    // The vector does not record the prevout's script; rebuild it from the
    // scriptSig's pubkey push. verify_signed's F12 check then ties the
    // rebuilt script to the signature — the digest (which includes
    // vExtraPayload) is the real work being verified.
    let ss = &tx.inputs[0].script_sig;
    let sig_len = ss[0] as usize;
    let rest = &ss[1 + sig_len..];
    let pk_len = rest[0] as usize;
    let pubkey = &rest[1..1 + pk_len];
    assert_eq!(pk_len, 33, "compressed pubkey push");
    let prev = PrevOut {
        value: 0, // not recorded; unused by the P2PKH legacy sighash
        script: p2pkh(&hash160(pubkey)),
    };
    builder::verify_signed(&tx, &[prev])
        .expect("Core's signature must verify against our legacy_sighash");
}

// ── select_future: the miner fee covers the payload bytes (test f) ──────────

#[test]
fn select_future_sizes_fee_on_the_payload() {
    // 40 × 4 RTM: enough to fund a 1 RTM payment + 100 RTM special fee.
    let coins: Vec<Coin> = (0..40).map(|i| coin(i as u8, 4 * COIN)).collect();
    let target = 101 * COIN; // payment + fee × COIN (the §3.5 total)
    const PAYLOAD: usize = 84; // serialized CFutureTx

    let fut =
        select_future(&coins, target, FeeRate::ECONOMY, Some(7), PAYLOAD).expect("future select");
    let k = fut.coins.len();
    let size =
        p2pkh_tx_size(k, fut.n_outputs()) + PAYLOAD + coinselect::compact_prefix_len(PAYLOAD);
    assert_eq!(fut.size_bytes, size, "size must include the payload");
    assert_eq!(
        fut.fee_sat,
        fee_for_size(FeeRate::ECONOMY, size),
        "fee sized on the full tx"
    );

    // The plain selection on the same coins skips the payload bytes.
    let plain = select(&coins, target, FeeRate::ECONOMY, Some(7)).expect("plain select");
    assert_eq!(plain.coins.len(), k, "same coins under both");
    let plain_size = p2pkh_tx_size(k, plain.n_outputs());
    assert_eq!(plain.size_bytes, plain_size);
    assert_eq!(plain.fee_sat, fee_for_size(FeeRate::ECONOMY, plain_size));
    assert!(
        fut.fee_sat > plain.fee_sat,
        "the future miner fee must strictly exceed the payload-free one"
    );

    // A balance that cannot cover payment + special fee.
    let poor: Vec<Coin> = (0..5).map(|i| coin(i as u8, 4 * COIN)).collect();
    assert!(
        matches!(
            select_future(&poor, target, FeeRate::ECONOMY, Some(7), PAYLOAD),
            Err(SelectError::InsufficientFunds { .. })
        ),
        "20 RTM cannot fund 101 RTM"
    );
}

// ── build_future end-to-end (test g) ────────────────────────────────────────

#[test]
fn build_future_end_to_end() {
    let kc = regtest();
    const PAYLOAD: usize = 84;

    // Selection: 5 × 24 RTM funding a 1 RTM payment + a 100 RTM special fee.
    let coins: Vec<Coin> = (0..5).map(|i| coin(i as u8, 24 * COIN)).collect();
    let target = 101 * COIN;
    let sel = select_future(&coins, target, FeeRate::ECONOMY, Some(0), PAYLOAD).expect("select");
    assert_eq!(sel.coins.len(), 5);
    assert!(sel.change_sat > 0);

    // One SpendInput per selected coin, each spent by its own keychain leaf.
    let inputs: Vec<SpendInput> = sel
        .coins
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let kp = KeyPath {
                account: 0,
                internal: false,
                index: i as u32,
            };
            let pk = kc.pubkey_at(0, false, i as u32).expect("leaf");
            SpendInput {
                outpoint: c.outpoint,
                value: c.amount_sat,
                prev_script: p2pkh(&hash160(&pk.serialize())),
                key_source: KeySource::KeyPath(kp),
            }
        })
        .collect();

    let pk_dst = kc.pubkey_at(0, false, 5).expect("destination leaf");
    let outputs = vec![
        // Output 0 is the recipient output the future locks (the RPC path's
        // lockOutputIndex; wallet.cpp pins it to 0 for SendMoney).
        TxOut {
            value: COIN,
            script: p2pkh(&hash160(&pk_dst.serialize())),
        },
        TxOut {
            value: sel.change_sat,
            script: p2pkh(&hash160(
                &kc.pubkey_at(0, true, 0).expect("change leaf").serialize(),
            )),
        },
    ];

    let params = FutureParams {
        maturity: 10,
        lock_time: -1,
        fee: 100, // whole RTM — the caller's spork-22 value
    };
    let signed = builder::build_future(&inputs, &outputs, 0, &params, &kc).expect("build_future");

    // The special-tx shape.
    assert_eq!(signed.tx.version, 3);
    assert_eq!(signed.tx.tx_type, 7);
    assert_eq!(signed.tx.nlocktime, 0);

    // The payload is a pure function of the params and the final vins.
    let payload = builder::future_payload(&params, 0, &signed.tx.inputs).expect("payload");
    assert_eq!(
        signed.tx.extra_payload, payload,
        "payload mismatch in the built tx"
    );
    let f = FutureTx::decode(&mut Decoder::new(&signed.tx.extra_payload)).expect("decode payload");
    assert_eq!(f.maturity, 10);
    assert_eq!(f.lock_time, -1);
    assert_eq!(f.fee, 100);
    assert_eq!(f.lock_output_index, 0);
    assert_eq!(f.inputs_hash, inputs_hash(&signed.tx.inputs));

    // §3.5 fee split: inputs − outputs covers the special fee (fee × COIN)
    // PLUS the miner fee — checkSpecialTxFee's exact requirement.
    let special = u64::from(f.fee) * COIN;
    let spent: u64 = signed.tx.outputs.iter().map(|o| o.value).sum();
    let left = sel.inputs_sat - spent;
    assert!(left >= special, "special fee not covered");
    assert_eq!(
        left - special,
        sel.fee_sat,
        "remainder must be exactly the sized miner fee"
    );

    // The Core signature standard verifies locally (decision 3).
    let prevouts: Vec<PrevOut> = inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    builder::verify_signed(&signed.tx, &prevouts).expect("verify_signed");
}

#[test]
fn build_future_rejects_bad_lock_index_and_non_p2pkh() {
    let kc = regtest();
    let pk = kc.pubkey_at(0, false, 0).expect("leaf");
    let in_script = p2pkh(&hash160(&pk.serialize()));
    let input = SpendInput {
        outpoint: OutPoint {
            txid: Txid::from_stored([1; 32]),
            vout: 0,
        },
        value: 10 * COIN,
        prev_script: in_script,
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 0,
        }),
    };
    let outputs = vec![TxOut {
        value: 9 * COIN,
        script: vec![0x6a, 0x00],
    }];
    let params = FutureParams {
        maturity: 10,
        lock_time: -1,
        fee: 0,
    };

    // Out-of-range lock index fails before any key material is touched.
    assert_eq!(
        builder::build_future(std::slice::from_ref(&input), &outputs, 7, &params, &kc),
        Err(BuildError::LockOutputIndex {
            index: 7,
            outputs: 1
        })
    );

    // A non-P2PKH prev script is rejected with the index.
    let bad = SpendInput {
        prev_script: {
            let mut s = vec![0x6a, 0x20];
            s.extend(std::iter::repeat_n(0, 32));
            s
        },
        ..input
    };
    assert_eq!(
        builder::build_future(&[bad], &outputs, 0, &params, &kc),
        Err(BuildError::NotP2pkh(0))
    );
}
