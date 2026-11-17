//! P6-A1b (PLAN §11): `raptoreum:` [`PaymentUri`] render→parse round trip.
//!
//! `PaymentUri` is the frozen spec-13 payment URI (BIP-21-style query). It had
//! directed unit tests but no property. The invariant: rendering a URI and
//! re-parsing it returns the SAME struct — for every combination of the
//! optional `amount`/`label`/`message` fields.
//!
//! The tricky part is percent-encoding: `render` percent-encodes all three
//! query values, `parse` percent-decodes them. The round trip holds because
//! `percent_decode` is the exact inverse of `percent_encode` (every non-
//! unreserved byte becomes `%XX`), so even values that contain `?`, `&`, `=`,
//! `%` or a literal `%25` survive. This property generates exactly those
//! hostile values to keep it honest.
//!
//! The field alphabet is a character class whose hyphen leads the class (a
//! leading `-` is a literal in a regex class), so the strategy never reads it
//! as a range.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::address::{Address, PaymentUri};
use rl_primitives::hash::Hash160;
use rl_primitives::network::{Chain, Params};

/// A hostile-but-valid field value: unreserved + reserved query characters,
/// a percent sign, and a little unicode. Kept free of NUL/control bytes so a
/// failure message stays readable.
const FIELD: &str = "[-a-zA-Z0-9 ?&#+%_.~é]{0,24}";

proptest! {
    #[test]
    fn payment_uri_render_parse_round_trip(
        chain_ix in 0usize..2,
        hash in any::<[u8; 20]>(),
        amount in prop::option::of(FIELD),
        label in prop::option::of(FIELD),
        message in prop::option::of(FIELD),
    ) {
        let params = Params::for_chain(Chain::ALL[chain_ix]);
        // A real base58 address (no `?`/`&`/`=`), so the address part stays
        // a single unambiguous token in both directions.
        let address = Address::p2pkh(Hash160::from_stored(hash)).display(&params);

        let uri = PaymentUri {
            address: address.clone(),
            amount,
            label,
            message,
        };
        let rendered = uri.render();
        let parsed = PaymentUri::parse(&rendered);
        prop_assert_eq!(parsed, Ok(uri.clone()), "render: {}", rendered);
    }
}
