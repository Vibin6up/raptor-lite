//! P3-H9 (Fable F12): strict `verify_signed`.
//!
//! (a) **The pubkey must spend the prevout.** A `scriptSig` carrying another
//!     key's pubkey must fail: `hash160(pubkey)` must equal the P2PKH prev
//!     script's 20 hash bytes — the same comparison Core's script engine
//!     makes at execution. A signature that verifies for a different key is
//!     not a signature that spends.
//!
//! (b) **STRICTENC hashtype rule.** Core's `IsDefinedHashtypeSignature`
//!     (src/script/interpreter.cpp:184-193 @458a069) strips only the
//!     `SIGHASH_ANYONECANPAY` bit (0x80) and requires the base to be
//!     ALL/NONE/SINGLE (1..=3). The old `& 0x1F` mask let reserved bits
//!     through — e.g. 0x41 — which Core refuses.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rl_primitives::hash::hash160;
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
use rl_wallet::builder::{self, BuildError, KeyPath, KeySource, PrevOut, SpendInput};
use rl_wallet::keys::Keychain;

fn regtest() -> Keychain {
    Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
}

fn p2pkh(pkh: &[u8]) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xA9, 0x14];
    s.extend_from_slice(pkh);
    s.push(0x88);
    s.push(0xAC);
    s
}

fn outpoint(n: u8) -> OutPoint {
    OutPoint {
        txid: rl_primitives::hash::Hash256::of(&[n; 32]),
        vout: 0,
    }
}

fn input(outpoint: OutPoint, value: u64, prev_script: Vec<u8>, index: u32) -> SpendInput {
    SpendInput {
        outpoint,
        value,
        prev_script,
        key_source: KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index,
        }),
    }
}

/// Sign input 0 of a one-input skeleton tx directly with a key pair
/// (`sign_input` checks the pair, not prevout ownership — the guard under
/// test is the `verify_signed` side).
fn sign_skeleton(tx: &RawTx, prev_script: &[u8], kc: &Keychain, index: u32) -> Vec<u8> {
    let leaf = kc.derive_key(0, false, index).expect("leaf");
    let pk = kc.pubkey_at(0, false, index).expect("pubkey");
    let slices: Vec<&[u8]> = vec![prev_script];
    builder::sign_input(tx, 0, &slices, &leaf.private_key, &pk.serialize()).expect("sign")
}

/// A one-input/one-output skeleton tx with an empty scriptSig.
fn skeleton(value: u64, output_script: Vec<u8>) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: outpoint(10),
            script_sig: Vec::new(),
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value,
            script: output_script,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

#[test]
fn script_sig_with_another_keys_pubkey_fails() {
    let kc = regtest();
    let pk_a = kc.pubkey_at(0, false, 0).expect("leaf A");
    let pk_b = kc.pubkey_at(0, false, 1).expect("leaf B");
    let prev_script = p2pkh(&hash160(&pk_a.serialize()));

    // B signs a tx claiming to spend A's prevout: the ECDSA signature is
    // perfectly valid for B, but the prevout belongs to A.
    let tx = skeleton(900_0000, p2pkh(&hash160(&pk_b.serialize())));
    let mut bad = tx.clone();
    bad.inputs[0].script_sig = sign_skeleton(&tx, &prev_script, &kc, 1);

    let prevouts = vec![PrevOut {
        value: 1_000_000,
        script: prev_script.clone(),
    }];
    let e = builder::verify_signed(&bad, &prevouts).expect_err("another key must fail");
    assert!(
        matches!(e, BuildError::PubkeyDoesNotSpendPrevout(0)),
        "expected the pubkey/prevout mismatch error: {e:?}"
    );

    // Positive control: the same flow signed by A (the prevout owner)
    // verifies.
    let mut good = tx.clone();
    good.inputs[0].script_sig = sign_skeleton(&tx, &prev_script, &kc, 0);
    builder::verify_signed(&good, &prevouts).expect("owner's signature must verify");
}

#[test]
fn reserved_hashtype_bits_fail_strictenc() {
    let kc = regtest();
    let pk = kc.pubkey_at(0, false, 0).expect("leaf");
    let prev_script = p2pkh(&hash160(&pk.serialize()));
    let input = input(outpoint(11), 1_000_000, prev_script.clone(), 0);
    let outputs = vec![TxOut {
        value: 990_0000,
        script: prev_script.clone(),
    }];
    let signed = builder::build(&[input], &outputs, &kc).expect("build");
    let prevouts = vec![PrevOut {
        value: 1_000_000,
        script: prev_script,
    }];
    builder::verify_signed(&signed.tx, &prevouts).expect("valid signature verifies");

    // The SIGHASH_ALL byte is 0x01 — the LAST byte of the sig push (the
    // scriptSig itself ends with the 33-byte pubkey). OR-ing in any reserved
    // bit (0x20/0x40/0x60) keeps the old `& 0x1F` mask happy (base 1) but
    // must fail under Core's STRICTENC rule — 0x41 is the Fable case.
    let push_len = signed.tx.inputs[0].script_sig[0] as usize;
    assert_eq!(
        signed.tx.inputs[0].script_sig[push_len], 0x01,
        "signed with ALL"
    );
    for reserved in [0x20u8, 0x40, 0x60] {
        for base in 1..=3u8 {
            let hashtype = reserved | base;
            let mut bad = signed.tx.clone();
            bad.inputs[0].script_sig[push_len] = hashtype;
            let e = builder::verify_signed(&bad, &prevouts).expect_err("reserved bits must fail");
            assert_eq!(
                e,
                BuildError::BadHashtype { index: 0, hashtype },
                "hashtype 0x{hashtype:02x} must be refused by STRICTENC"
            );
        }
    }
}
