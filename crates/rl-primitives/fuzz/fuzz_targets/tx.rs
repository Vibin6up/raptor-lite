//! Fuzz target: `tx` — arbitrary byte strings through [`RawTx::decode`],
//! plus the per-type `vExtraPayload` decoders for every special payload
//! (spec 04 types 1–10).
//!
//! Invariants: a decoded transaction re-encodes byte-identically to the
//! consumed input; `txid` is sha256d of the serialization;
//! `hidden_from_filtered_blocks` agrees with its predicate; and feeding a
//! v3 special payload into its per-type decoder yields either a typed
//! error or a struct — never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::special::ProTxPayload;
use rl_primitives::tx::{AssetMeta, CoinbaseV2, FutureTx, RawTx};

fuzz_target!(|data: &[u8]| {
    let mut d = Decoder::new(data);
    let Ok(tx) = RawTx::decode(&mut d) else {
        // Truncated / non-canonical length / oversized IO count: rejection
        // is the contract.
        return;
    };

    // Re-encoding is byte-identical to the consumed prefix.
    let consumed = data.len() - d.remaining();
    let mut e = Encoder::new();
    tx.encode(&mut e).expect("tx encode");
    let wire = e.finish();
    assert_eq!(wire.len(), consumed, "re-encode must consume exactly the input");
    assert_eq!(&wire[..], &data[..consumed], "re-encode must be byte-identical");

    // The txid is the sha256d digest of the serialization (AGENTS rule 7:
    // stored bytes are the wire digest; `Hash256::of` is the natural one).
    assert_eq!(tx.txid(), Hash256::of(&wire));

    // The filtered-block exclusion predicate must hold by construction.
    assert_eq!(
        tx.hidden_from_filtered_blocks(),
        tx.version == 3 && tx.tx_type > 5,
        "hidden_from_filtered_blocks disagrees with its predicate"
    );

    // Per-type special payload decode (version 3 && type != 0 carries the
    // payload). Every decoder must be total over arbitrary bytes: typed
    // error or success, never a panic.
    if tx.version == 3 && tx.tx_type != 0 {
        let p = &tx.extra_payload;
        match tx.tx_type {
            1 | 2 | 3 | 4 | 6 => {
                // ProTx family + quorum commitment tx (CFinalCommitmentTxPayload).
                let _ = ProTxPayload::parse(tx.tx_type as u8, p);
            }
            5 => {
                // CbTx v2 coinbase payload (fixed 70-byte layout).
                let mut pd = Decoder::new(p);
                let _ = CoinbaseV2::decode(&mut pd);
            }
            7 => {
                // CFutureTx.
                let mut pd = Decoder::new(p);
                let _ = FutureTx::decode(&mut pd);
            }
            8 => {
                // CNewAssetTx: AssetMeta decodes the head of the payload.
                let mut pd = Decoder::new(p);
                let _ = AssetMeta::decode(&mut pd);
            }
            _ => {
                // Types 9/10 and unknown types > 10 have no dedicated
                // struct: the payload stays a passthrough blob on RawTx
                // (spec 04), already exercised above by the round-trip.
            }
        }
    }
});
