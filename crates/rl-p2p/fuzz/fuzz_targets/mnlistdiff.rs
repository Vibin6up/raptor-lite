//! Fuzz target: `mnlistdiff` — arbitrary frame payload bytes through the
//! `mnlistdiff` decode path: [`MnListDiff`] (PMT + [`CbTx`] + MN list +
//! quorum lists) and each embedded sub-decoder directly.
//!
//! Invariants: a decoded diff re-encodes byte-identically to the consumed
//! input; truncated / oversized-count / non-canonical inputs yield a typed
//! error, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_p2p::mn::{CbTx, FinalCommitment, MnListDiff, QuorumRef, SmlEntry};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};

fuzz_target!(|data: &[u8]| {
    // 1) Full mnlistdiff decode: base/block hashes, partial merkle tree,
    //    the CbTx coinbase, deleted/minted MN lists, deleted/new quorums.
    let mut d = Decoder::new(data);
    if let Ok(diff) = MnListDiff::decode(&mut d) {
        // Byte-exact round-trip of the consumed prefix.
        let consumed = data.len() - d.remaining();
        let mut e = Encoder::new();
        diff.encode(&mut e).expect("mnlistdiff encode");
        let wire = e.finish();
        assert_eq!(wire.len(), consumed, "re-encode must consume exactly the input");
        assert_eq!(&wire[..], &data[..consumed], "re-encode must be byte-identical");
    }

    // 2) The sub-decoders Core embeds in the frame, fed the raw bytes on
    //    their own: CbTx (the coinbase tx, incl. its v3 extra payload),
    //    FinalCommitment (quorum commitment), SmlEntry, QuorumRef.
    //    Each must be total: typed error or success, never a panic.
    let mut d2 = Decoder::new(data);
    let _ = CbTx::decode(&mut d2);

    let mut d3 = Decoder::new(data);
    let _ = FinalCommitment::decode(&mut d3);

    let mut d4 = Decoder::new(data);
    let _ = SmlEntry::decode(&mut d4);

    let mut d5 = Decoder::new(data);
    let _ = QuorumRef::decode(&mut d5);
});
