//! Fuzz target: `block` — `Block::decode` on ARBITRARY wire bytes
//! (finding 017 item 3): a block is peer bytes on the wire, and the
//! product decodes what the peers send.
//!
//! Invariant: decode is total — a typed error or a block, never a panic;
//! and a decoded block re-encodes to a form that re-decodes to the same
//! block (header hash and transaction list preserved).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::block::Block;
use rl_primitives::encoding::{Decoder, Decodable, Encoder, Encodable};

fuzz_target!(|data: &[u8]| {
    let block = match Block::decode(&mut Decoder::new(data)) {
        Ok(b) => b,
        Err(_) => return, // typed rejection
    };
    let mut e = Encoder::new();
    block.encode(&mut e).expect("a decoded block must re-encode");
    let wire = e.finish();
    let again = Block::decode(&mut Decoder::new(&wire))
        .expect("the re-encoded block must re-decode");
    assert_eq!(again.header.hash(), block.header.hash(), "header hash round-trip");
    assert_eq!(
        again.transactions.len(),
        block.transactions.len(),
        "transaction count round-trip"
    );
});
