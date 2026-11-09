//! Builder vector tests (P3-B3-1).
//!
//! Two sources of truth:
//!
//! 1. **The keychain flow** — `build` derives the spending keys from a fixed
//!    seed, signs a standard type-0 P2PKH payment, and the result must
//!    (a) re-serialize and re-parse with `RawTx::decode` byte-for-byte and
//!    (b) pass `verify_signed`. Flipping any scriptSig byte must fail
//!    `verify_signed`.
//! 2. **The `test-vectors/sighash/` corpus** (P1-B3, captured against
//!    `raptoreumd` develop@458a069): every recorded tx rebuilt through the
//!    builder's signing path (`builder::sign_input`) must produce a
//!    byte-identical scriptSig (RFC 6979 + low-S determinism), and the
//!    recorded fully-signed tx must pass `builder::verify_signed`. A flipped
//!    scriptSig byte in the recorded tx must fail it.
//!
//! The corpus keys are regtest test keys recorded in the vector files
//! (public corpus data); they never appear in this test's output.

#![allow(clippy::expect_used, clippy::unwrap_used)] // vector tests panic on mismatch (clippy.toml intent)

use rl_primitives::ecdsa;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxOut};
use rl_wallet::builder::{self, BuildError, KeyPath, KeySource, PrevOut, SpendInput};
use rl_wallet::keys::Keychain;

const VEC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/sighash");

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd-length hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn p2pkh(pkh: &[u8]) -> Vec<u8> {
    let mut s = vec![0x76, 0xA9, 0x14];
    s.extend_from_slice(pkh);
    s.push(0x88);
    s.push(0xAC);
    s
}

fn decode_tx(hex: &str, what: &str) -> RawTx {
    let raw = hex_decode(hex);
    let mut d = Decoder::new(&raw);
    let tx = RawTx::decode(&mut d).unwrap_or_else(|e| panic!("{what}: decode: {e}"));
    assert!(d.is_finished(), "{what}: trailing bytes after decode");
    tx
}

fn serialize(tx: &RawTx) -> Vec<u8> {
    let mut e = Encoder::new();
    tx.encode(&mut e).expect("encode");
    e.finish()
}

// ---------------------------------------------------------------------------
// Keychain flow: build → re-parse → verify → tamper
// ---------------------------------------------------------------------------

fn regtest_keychain() -> Keychain {
    Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
}

#[test]
fn built_tx_decodes_and_verifies_and_tamper_fails() {
    let kc = regtest_keychain();
    let pk_ext = kc.pubkey_at(0, false, 0).expect("ext leaf");
    let pk_chg = kc.pubkey_at(0, true, 0).expect("chg leaf");
    let in_script = p2pkh(&rl_primitives::hash::hash160(&pk_ext.serialize()));

    let input = SpendInput {
        outpoint: OutPoint {
            txid: Hash256::of(b"builder-test-previous-txid"),
            vout: 0,
        },
        value: 100_0000,
        prev_script: in_script.clone(),
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 0,
        }),
    };
    let outputs = vec![
        TxOut {
            value: 50_0000,
            script: p2pkh(&rl_primitives::hash::hash160(&pk_ext.serialize())),
        },
        TxOut {
            value: 49_0000,
            script: p2pkh(&rl_primitives::hash::hash160(&pk_chg.serialize())),
        },
    ];

    let signed = builder::build(&[input], &outputs, &kc).expect("build");
    assert_eq!(signed.tx.version, 2, "Core default nVersion");
    assert_eq!(signed.tx.tx_type, 0);
    assert_eq!(signed.tx.nlocktime, 0);
    assert_eq!(signed.tx.inputs[0].sequence, 0xFFFF_FFFF);

    // (a) re-parse: serialize → decode must round-trip exactly.
    let raw = serialize(&signed.tx);
    let mut d = Decoder::new(&raw);
    let decoded = RawTx::decode(&mut d).expect("re-decode");
    assert!(d.is_finished());
    assert_eq!(decoded, signed.tx);

    // (b) verify against the spent prev-out (tamper coverage lives in
    // verify_signed_fails_on_every_flipped_byte).
    let prevouts = vec![PrevOut {
        value: 100_0000,
        script: in_script,
    }];
    builder::verify_signed(&signed.tx, &prevouts).expect("verify_signed");
}

#[test]
fn verify_signed_fails_on_every_flipped_byte() {
    let kc = regtest_keychain();
    let pk_ext = kc.pubkey_at(0, false, 0).expect("ext leaf");
    let in_script = p2pkh(&rl_primitives::hash::hash160(&pk_ext.serialize()));
    let input = SpendInput {
        outpoint: OutPoint {
            txid: Hash256::of(b"builder-flip-test-txid"),
            vout: 0,
        },
        value: 100_0000,
        prev_script: in_script.clone(),
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 0,
        }),
    };
    let outputs = vec![TxOut {
        value: 99_0000,
        script: in_script.clone(),
    }];
    let signed = builder::build(&[input], &outputs, &kc).expect("build");
    let prevouts = vec![PrevOut {
        value: 100_0000,
        script: in_script,
    }];

    let orig = signed.tx.inputs[0].script_sig.clone();
    for i in 0..orig.len() {
        let mut bad = signed.tx.clone();
        bad.inputs[0].script_sig[i] ^= 0xFF;
        let err = builder::verify_signed(&bad, &prevouts).expect_err("flipped byte must fail");
        assert!(
            matches!(
                err,
                BuildError::VerifyEcdsa { .. }
                    | BuildError::BadScriptSig(_)
                    | BuildError::BadHashtype { .. }
                    | BuildError::BadPublicKey(_)
                    | BuildError::PubkeyDoesNotSpendPrevout(_)
                    | BuildError::InvalidSignature(_)
            ),
            "flip at {i}: {err:?}"
        );
    }
}

#[test]
fn multi_input_build_signs_every_input() {
    let kc = regtest_keychain();
    let inputs = [0u8, 1].map(|n| {
        let pk = kc.pubkey_at(0, false, n.into()).expect("leaf");
        SpendInput {
            outpoint: OutPoint {
                txid: Hash256::of(&[n.wrapping_add(0x10); 32]),
                vout: 0,
            },
            value: 100_0000,
            prev_script: p2pkh(&rl_primitives::hash::hash160(&pk.serialize())),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: n.into(),
            }),
        }
    });
    let pk0 = kc.pubkey_at(0, false, 0).expect("leaf");
    let outputs = vec![TxOut {
        value: 199_0000,
        script: p2pkh(&rl_primitives::hash::hash160(&pk0.serialize())),
    }];

    let signed = builder::build(&inputs, &outputs, &kc).expect("build");
    let prevouts = inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect::<Vec<_>>();
    builder::verify_signed(&signed.tx, &prevouts).expect("verify_signed");
}

#[test]
fn build_refuses_bad_shapes() {
    let kc = regtest_keychain();
    let pk = kc.pubkey_at(0, false, 0).expect("leaf");
    let script = p2pkh(&rl_primitives::hash::hash160(&pk.serialize()));

    // No inputs.
    assert_eq!(
        builder::build(
            &[],
            &[TxOut {
                value: 1,
                script: script.clone()
            }],
            &kc
        ),
        Err(BuildError::EmptyInputs)
    );
    // No outputs.
    let input = SpendInput {
        outpoint: OutPoint {
            txid: Hash256::of(b"no-output-test-txid"),
            vout: 0,
        },
        value: 1_0000,
        prev_script: script.clone(),
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 0,
        }),
    };
    assert_eq!(
        builder::build(std::slice::from_ref(&input), &[], &kc),
        Err(BuildError::EmptyOutputs)
    );
    // Non-P2PKH prev script (P2SH shape).
    let p2sh = vec![0xA9u8, 0x14]
        .into_iter()
        .chain(vec![0u8; 20])
        .chain([0x87])
        .collect();
    let bad = SpendInput {
        outpoint: input.outpoint,
        value: 1_0000,
        prev_script: p2sh,
        key_source: input.key_source,
    };
    assert_eq!(
        builder::build(
            &[bad],
            &[TxOut {
                value: 999,
                script: script.clone()
            }],
            &kc
        ),
        Err(BuildError::NotP2pkh(0))
    );
    // Key path that does not spend the script (different leaf).
    let wrong_key = SpendInput {
        outpoint: input.outpoint,
        value: 1_0000,
        prev_script: script,
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index: 9,
        }),
    };
    let err = builder::build(
        &[wrong_key],
        &[TxOut {
            value: 999,
            script: p2pkh(&rl_primitives::hash::hash160(&pk.serialize())),
        }],
        &kc,
    )
    .unwrap_err();
    assert!(
        matches!(err, BuildError::KeyDoesNotMatchScript { index: 0, .. }),
        "got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Corpus: test-vectors/sighash/*.json rebuilt through the builder
// ---------------------------------------------------------------------------

#[test]
fn sighash_corpus_rebuilt_is_byte_identical() {
    let dir = std::path::Path::new(VEC);
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
    paths.sort();
    assert!(
        paths.len() >= 4,
        "expected >= 4 sighash vectors, found {}",
        paths.len()
    );

    let mut kept = 0usize;
    for path in &paths {
        let fname = path.file_name().unwrap().to_string_lossy().into_owned();
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {fname}: {e}")),
        )
        .unwrap_or_else(|e| panic!("parse {fname}: {e}"));

        // builder::sign_input signs SIGHASH_ALL only (this test asserts the
        // hashtype byte 0x01); non-ALL vectors live in rl-primitives' sighash test.
        if v["hashtype"] != 1 {
            continue;
        }
        kept += 1;

        let unsigned = decode_tx(v["unsigned_raw_hex"].as_str().unwrap(), &fname);
        let signed = decode_tx(v["signed_raw_hex"].as_str().unwrap(), &fname);
        let idx = v["signing_input_index"].as_u64().unwrap() as usize;
        let wif = v["private_key_wif"].as_str().unwrap();
        let pub_hex = v["public_key_hex"].as_str().unwrap();
        let recorded_sig = v["produced_signature_der_hex"].as_str().unwrap();
        let recorded_script_sig = v["script_sig_hex"].as_str().unwrap();
        let expected_txid = v["txid"].as_str().unwrap();

        let secret = ecdsa::secret_key_from_wif(wif)
            .unwrap_or_else(|e| panic!("{fname}: WIF (corpus key): {e}"));
        let pubkey =
            ecdsa::pubkey_from_hex(pub_hex).unwrap_or_else(|e| panic!("{fname}: pubkey hex: {e}"));

        let prev_scripts: Vec<Vec<u8>> = v["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| hex_decode(i["prev_script_hex"].as_str().unwrap()))
            .collect();
        let slices: Vec<&[u8]> = prev_scripts.iter().map(Vec::as_slice).collect();

        // Rebuild the signature through the builder — byte-identical to
        // raptoreumd's recorded scriptSig (RFC 6979 + low-S determinism).
        let rebuilt = builder::sign_input(&unsigned, idx, &slices, &secret, &pubkey.serialize())
            .unwrap_or_else(|e| panic!("{fname}: sign_input: {e}"));
        assert_eq!(
            hex_encode(&rebuilt),
            recorded_script_sig,
            "{fname}: rebuilt scriptSig differs"
        );
        // The DER part is the first push minus the hashtype byte:
        // [L][DER (L-1 bytes)][0x01] …
        let l = rebuilt[0] as usize;
        assert_eq!(
            hex_encode(&rebuilt[1..l]),
            recorded_sig,
            "{fname}: rebuilt DER differs"
        );
        assert_eq!(rebuilt[l], 0x01, "{fname}: hashtype byte");

        // The recorded fully-signed tx re-verifies, and its txid matches.
        assert_eq!(
            signed.txid().to_display_hex(),
            expected_txid,
            "{fname}: recorded txid mismatch"
        );
        let prevouts: Vec<PrevOut> = v["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(pos, _)| PrevOut {
                value: 0, // the corpus does not record input values; P2PKH sighash ignores them
                script: prev_scripts[pos].clone(),
            })
            .collect();
        builder::verify_signed(&signed, &prevouts)
            .unwrap_or_else(|e| panic!("{fname}: verify_signed: {e}"));

        // And a flipped scriptSig byte in the recorded tx fails it.
        let sig_len = signed.inputs[idx].script_sig.len();
        for pos in [0usize, 1, sig_len / 2, sig_len - 1] {
            let mut bad = signed.clone();
            bad.inputs[idx].script_sig[pos] ^= 0xFF;
            assert!(
                builder::verify_signed(&bad, &prevouts).is_err(),
                "{fname}: flip at {pos} must fail"
            );
        }
    }
    assert!(
        kept >= 4,
        "expected >= 4 SIGHASH_ALL sighash vectors, found {kept}"
    );
}
