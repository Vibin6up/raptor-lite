//! Fuzz target: `uri` — arbitrary byte strings (interpreted lossily as
//! text) through the `raptoreum:` payment link parser the app ships
//! ([`PaymentUri::parse_link`], spec 13; P6-V30: the GUI's Send form reads
//! links through it, so this fuzzes the shipped parser).
//!
//! Invariants: parse is total over arbitrary input — typed error or
//! success, never a panic; and a parsed URI renders to the canonical form,
//! which re-parses to the identical logical fields (round-trip composes).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::address::PaymentUri;

fuzz_target!(|data: &[u8]| {
    // The URI is text on the wire; map arbitrary bytes to a (possibly
    // lossy) string so non-UTF-8 soup exercises the parser too.
    let s = String::from_utf8_lossy(data);
    match PaymentUri::parse_link(&s) {
        Ok(uri) => {
            // render is the canonical form (amount → label → message,
            // RFC3986 percent-encoding); re-parsing it must round-trip
            // every logical field.
            let rendered = uri.render();
            let again = PaymentUri::parse_link(&rendered)
                .expect("the rendered canonical URI must re-parse");
            assert_eq!(again.address, uri.address, "address round-trip");
            assert_eq!(again.amount, uri.amount, "amount round-trip");
            assert_eq!(again.label, uri.label, "label round-trip");
            assert_eq!(again.message, uri.message, "message round-trip");
        }
        Err(_) => {} // typed refusal: scheme / address / req- / repeated amount
    }
});
