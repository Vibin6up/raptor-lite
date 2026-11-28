//! P6-AS1 golden vectors: `NewAssetTx` (type 8) and `MintAssetTx` (type 10)
//! payloads captured from regtest Core (`tests/vectors/asset_*_regtest.json`,
//! sources inside each file; plus the older P0-05 captures in
//! `test-vectors/assets/`). Core is the judge:
//!
//! - every payload decodes and re-encodes byte for byte, and the whole tx too;
//! - the decoded fields equal Core's own `getrawtransaction <txid> 1` view;
//! - each mint's `vchSig` recovers to the asset's owner key over
//!   [`mint_sign_string`] with the supply before that mint (0, then 100), and
//!   not with any other supply: the sign string is exactly Core's.

// The helpers below sit outside `#[test]` fns, where clippy.toml's
// allow-unwrap/expect-in-tests does not reach; a vector mismatch must panic.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_primitives::address::Address;
use rl_primitives::asset_tx::{
    ASSET_PAYLOAD_VERSION, MintAssetTx, NewAssetTx, asset_id_for_txid, is_valid_root_name,
    mint_sign_string,
};
use rl_primitives::ecdsa::recover_compact;
use rl_primitives::encoding::{Decoder, write_varint};
use rl_primitives::hash::sha256d;
use rl_primitives::network::Params;
use rl_primitives::tx::{RawTx, TxType, inputs_hash};
use rl_primitives::{Decodable, Encodable, Encoder, Hash160, Hash256};

fn read(rel: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The raw token after `"key":` in a flat JSON file (quotes stripped).
fn field<'a>(text: &'a str, key: &str) -> &'a str {
    let pat = format!("\"{key}\":");
    let at = text.find(&pat).unwrap_or_else(|| panic!("no key {key}")) + pat.len();
    let rest = text[at..].trim_start();
    if let Some(s) = rest.strip_prefix('"') {
        &s[..s.find('"').expect("closing quote")]
    } else {
        let end = rest.find([',', '\n', '}']).expect("value end");
        rest[..end].trim()
    }
}

fn num(text: &str, key: &str) -> i64 {
    field(text, key)
        .parse()
        .unwrap_or_else(|e| panic!("{key}: {e}"))
}

fn flag(text: &str, key: &str) -> bool {
    match field(text, key) {
        "true" => true,
        "false" => false,
        other => panic!("{key}: not a bool: {other}"),
    }
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// Decode a raw tx, check it re-encodes byte for byte and has `txid`.
fn decode_tx(raw_hex: &str, txid: &str) -> RawTx {
    let raw = unhex(raw_hex);
    let mut d = Decoder::new(&raw);
    let tx = RawTx::decode(&mut d).expect("raw tx decodes");
    assert!(d.is_finished(), "raw tx has trailing bytes");
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    assert_eq!(e.finish(), raw, "raw tx re-encode differs");
    assert_eq!(tx.txid().to_display_hex(), txid, "txid");
    tx
}

/// `CMessageSigner` digest: SHA256d(varstr(magic) ‖ varstr(message))
/// (messagesigner.cpp:24-30, magic in util/validation.cpp:20). Test-local so
/// this card does not depend on P6-AS2's signing helpers.
fn signed_message_digest(message: &str) -> [u8; 32] {
    const MAGIC: &[u8] = b"DarkCoin Signed Message:\n";
    let mut buf = Vec::new();
    write_varint(MAGIC.len() as u64, &mut buf);
    buf.extend_from_slice(MAGIC);
    write_varint(message.len() as u64, &mut buf);
    buf.extend_from_slice(message.as_bytes());
    sha256d(&buf)
}

/// The key id `vchSig` recovers to over `message`, if any.
fn signer(message: &str, sig: &[u8]) -> Option<Hash160> {
    let pk = recover_compact(&signed_message_digest(message), sig).ok()?;
    let compressed = sig[0] >= 31;
    let bytes = if compressed {
        pk.serialize().to_vec()
    } else {
        pk.serialize_uncompressed().to_vec()
    };
    Some(Hash160::of(&bytes))
}

fn p2pkh_hash(addr: &str, params: &Params) -> Hash160 {
    match Address::parse(addr, params).expect("address parses") {
        Address::P2pkh(h) => h,
        other => panic!("not P2PKH: {other:?}"),
    }
}

fn create_vector() -> (String, RawTx, NewAssetTx) {
    let v = read("tests/vectors/asset_create_regtest.json");
    let tx = decode_tx(field(&v, "raw_hex"), field(&v, "txid"));
    let payload = NewAssetTx::from_payload(&tx.extra_payload).expect("NewAssetTx decodes");
    (v, tx, payload)
}

#[test]
fn create_vector_round_trips_and_matches_cores_view() {
    let params = Params::REGTEST;
    let (v, tx, a) = create_vector();
    assert_eq!(i64::from(tx.version), num(&v, "core_version"));
    assert_eq!(tx.tx_type, TxType::NewAsset.to_u8() as u16);
    assert_eq!(i64::from(tx.tx_type), num(&v, "core_type"));
    assert_eq!(tx.extra_payload, unhex(field(&v, "core_extra_payload")));
    assert_eq!(
        a.to_payload(),
        tx.extra_payload,
        "payload re-encode differs"
    );

    assert_eq!(a.version, ASSET_PAYLOAD_VERSION);
    assert_eq!(a.name, field(&v, "core_name"));
    assert!(is_valid_root_name(&a.name));
    assert_eq!(a.is_root(), flag(&v, "core_is_root"));
    assert!(a.sub_asset.is_none());
    assert_eq!(a.is_unique, flag(&v, "core_is_unique"));
    assert_eq!(i64::from(a.max_mint_count), num(&v, "core_max_mint_count"));
    assert_eq!(a.updatable, flag(&v, "core_updatable"));
    assert_eq!(i64::from(a.decimal_point), num(&v, "core_decimal_point"));
    assert_eq!(a.reference_hash, field(&v, "core_reference_hash"));
    assert_eq!(i64::from(a.fee), num(&v, "core_fee"));
    assert_eq!(
        i64::from(a.distribution_type),
        num(&v, "core_distribution_type")
    );
    assert_eq!(
        Address::p2pkh(a.target_address).display(&params),
        field(&v, "core_target_address")
    );
    assert_eq!(
        Address::p2pkh(a.owner_address).display(&params),
        field(&v, "core_owner_address")
    );
    assert_eq!(
        a.collateral_address,
        Hash160::ZERO,
        "type 0: no collateral address"
    );
    assert_eq!(
        i64::from(a.issue_frequency),
        num(&v, "core_issue_frequency")
    );
    assert_eq!(a.amount, num(&v, "core_amount"));
    assert_eq!(i64::from(a.ex_chain_type), num(&v, "core_ex_chain_type"));
    assert!(a.external_payout_script.is_empty());
    assert_eq!(a.external_txid, Hash256::ZERO);
    assert_eq!(a.external_confirmations, 0);
    assert_eq!(
        a.inputs_hash.to_display_hex(),
        field(&v, "core_inputs_hash")
    );
    assert_eq!(
        a.inputs_hash,
        inputs_hash(&tx.inputs),
        "replay hash covers the vins"
    );
    // A root create carries no special outputs: one RTM change output.
    assert_eq!(tx.outputs.len(), 1);
}

#[test]
fn mint_vectors_round_trip_and_sign_strings_recover_the_owner() {
    let params = Params::REGTEST;
    let (_, create_tx, created) = create_vector();
    let v = read("tests/vectors/asset_mint_regtest.json");
    let asset_id = field(&v, "asset_id");
    assert_eq!(
        asset_id,
        asset_id_for_txid(&create_tx.txid()),
        "asset id = create txid"
    );
    assert_eq!(field(&v, "asset_name"), created.name);
    let owner = p2pkh_hash(field(&v, "owner_address"), &params);
    let target = p2pkh_hash(field(&v, "target_address"), &params);
    assert_eq!(
        (owner, target),
        (created.owner_address, created.target_address)
    );

    for n in ["mint1", "mint2"] {
        let key = |k: &str| format!("{n}_{k}");
        let tx = decode_tx(field(&v, &key("raw_hex")), field(&v, &key("txid")));
        assert_eq!(tx.tx_type, TxType::MintAsset.to_u8() as u16);
        assert_eq!(i64::from(tx.tx_type), num(&v, &key("core_type")));
        assert_eq!(
            tx.extra_payload,
            unhex(field(&v, &key("core_extra_payload")))
        );
        let m = MintAssetTx::from_payload(&tx.extra_payload).expect("MintAssetTx decodes");
        assert_eq!(
            m.to_payload(),
            tx.extra_payload,
            "{n}: payload re-encode differs"
        );
        assert_eq!(m.version, ASSET_PAYLOAD_VERSION);
        assert_eq!(m.asset_id, field(&v, &key("core_asset_id")));
        assert_eq!(m.asset_txid().unwrap(), create_tx.txid());
        assert_eq!(i64::from(m.fee), num(&v, &key("core_fee")));
        assert_eq!(
            m.inputs_hash.to_display_hex(),
            field(&v, &key("core_inputs_hash"))
        );
        assert_eq!(m.inputs_hash, inputs_hash(&tx.inputs));
        assert_eq!(m.sig.len(), 65, "{n}: compact signature");

        let before = num(&v, &key("supply_before"));
        let after = num(&v, &key("supply_after"));
        assert_eq!(
            after - before,
            created.amount / 100_000_000,
            "{n}: supply in whole units"
        );
        let before = u64::try_from(before).unwrap();
        let msg = mint_sign_string(&created.name, &owner, &target, before, &m, &params);
        assert_eq!(
            signer(&msg, &m.sig),
            Some(owner),
            "{n}: sig recovers the owner"
        );
        // Any other supply (or chain) gives a different message and key.
        for wrong in [
            before + 1,
            before.wrapping_sub(1),
            before + 100,
            before * 10 + 1,
        ] {
            let bad = mint_sign_string(&created.name, &owner, &target, wrong, &m, &params);
            assert_ne!(signer(&bad, &m.sig), Some(owner), "{n}: supply {wrong}");
        }
        let main = mint_sign_string(&created.name, &owner, &target, before, &m, &Params::MAINNET);
        assert_ne!(signer(&main, &m.sig), Some(owner), "{n}: mainnet addresses");
    }
}

/// The older P0-05 captures (`test-vectors/assets/`, Core 458a069): the same
/// round trip plus the first-mint signature (supply 0).
#[test]
fn p0_05_asset_vectors_round_trip_too() {
    let params = Params::REGTEST;
    let c = read("../../test-vectors/assets/newasset_create.json");
    let ctx = decode_tx(field(&c, "raw_hex"), field(&c, "txid"));
    let a = NewAssetTx::from_payload(&ctx.extra_payload).unwrap();
    assert_eq!(a.to_payload(), ctx.extra_payload);
    assert!(a.is_root());
    assert_eq!(a.inputs_hash, inputs_hash(&ctx.inputs));

    let m = read("../../test-vectors/assets/mintasset.json");
    let mtx = decode_tx(field(&m, "raw_hex"), field(&m, "txid"));
    let mint = MintAssetTx::from_payload(&mtx.extra_payload).unwrap();
    assert_eq!(mint.to_payload(), mtx.extra_payload);
    assert_eq!(mint.asset_id, asset_id_for_txid(&ctx.txid()));
    let msg = mint_sign_string(
        &a.name,
        &a.owner_address,
        &a.target_address,
        0,
        &mint,
        &params,
    );
    assert_eq!(signer(&msg, &mint.sig), Some(a.owner_address));
}
