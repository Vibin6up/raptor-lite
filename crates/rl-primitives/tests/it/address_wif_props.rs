//! P6-A1b (PLAN §11): `Address` and WIF encode→decode round trips, per chain.
//!
//! Both codecs are frozen P1-B2 shapes that already had directed unit tests
//! (the `mod tests` in `src/address.rs`) but no properties. These two
//! properties close that gap over the random range:
//!
//!   * an address (P2PKH or P2SH) displays on its chain and re-parses to the
//!     same value — for BOTH chains (mainnet prefixes 60/16, regtest 140/19);
//!   * a 32-byte private key encodes to WIF (compressed or not) and decodes
//!     back to the same key + compression flag — for both chains.
//!
//! The round trips are exact: base58Check carries a checksum, so any
//! corruption of either encoding would fail `parse`/`wif_parse`, and a wrong
//! chain prefix is rejected (`parse` keeps its chain's prefixes, `wif_parse`
//! requires the chain's WIF prefix).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::address::{Address, wif_encode, wif_parse};
use rl_primitives::hash::Hash160;
use rl_primitives::network::{Chain, Params};

/// One random classic address: P2PKH or P2SH from a random key hash.
fn addr(p2sh: bool, hash: [u8; 20]) -> Address {
    if p2sh {
        Address::p2sh(Hash160::from_stored(hash))
    } else {
        Address::p2pkh(Hash160::from_stored(hash))
    }
}

proptest! {
    // Address display→parse round trip, per chain, P2PKH and P2SH.
    #[test]
    fn address_display_parse_round_trip(
        chain_ix in 0usize..2,
        p2sh in any::<bool>(),
        hash in any::<[u8; 20]>(),
    ) {
        let params = Params::for_chain(Chain::ALL[chain_ix]);
        let a = addr(p2sh, hash);
        let s = a.display(&params);
        // Re-parse on the SAME chain: exact round trip.
        prop_assert_eq!(Address::parse(&s, &params), Ok(a.clone()));
        // A mainnet address is NOT a regtest address (and vice versa): the
        // prefix belongs to exactly one chain, so the other chain rejects it.
        let other = Params::for_chain(Chain::ALL[1 - chain_ix]);
        prop_assert!(
            Address::parse(&s, &other).is_err(),
            "address {} parsed on the wrong chain",
            s
        );
    }

    // WIF encode→decode round trip, per chain, compressed and uncompressed.
    #[test]
    fn wif_round_trip(
        chain_ix in 0usize..2,
        compressed in any::<bool>(),
        key in any::<[u8; 32]>(),
    ) {
        let params = Params::for_chain(Chain::ALL[chain_ix]);
        let enc = wif_encode(&key, compressed, &params);
        prop_assert_eq!(
            wif_parse(&enc, &params),
            Ok((key.to_vec(), compressed)),
            "WIF did not round-trip on {:?} (compressed = {})",
            Chain::ALL[chain_ix],
            compressed
        );
        // A WIF belongs to exactly one chain: the other chain's prefix rejects it.
        let other = Params::for_chain(Chain::ALL[1 - chain_ix]);
        prop_assert!(
            wif_parse(&enc, &other).is_err(),
            "WIF {} parsed on the wrong chain",
            enc
        );
    }
}
