//! `raptoreum:` URI integration tests (P5-A3-1, decision 1) through the
//! public API: valid URIs, bad schemes, bad amounts, extra params ignored,
//! and the build round trip.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_core::Params;
use rl_gui::vm::send::uri::{build, parse};

// Fixed key hashes (base58Check strings verified by Address::parse in
// vm/uri.rs's unit tests): mainnet prefix 60 / regtest prefix 140.
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

fn regtest() -> Params {
    Params::REGTEST
}

#[test]
fn valid_uri_parses() {
    let p = parse(
        &format!("raptoreum:{REGTEST_ADDR}?amount=2.5&label=coffee"),
        &regtest(),
    )
    .expect("valid");
    assert_eq!(p.address, REGTEST_ADDR);
    assert_eq!(p.amount.as_deref(), Some("2.5"));
    assert_eq!(p.label.as_deref(), Some("coffee"));
}

#[test]
fn uri_without_query_parses() {
    let p = parse(&format!("raptoreum:{REGTEST_ADDR}"), &regtest()).expect("bare");
    assert_eq!(p.address, REGTEST_ADDR);
    assert_eq!(p.amount, None);
    assert_eq!(p.label, None);
}

#[test]
fn bad_scheme_is_rejected() {
    for uri in ["bitcoin:abc", "raptoreumx:", "http://raptoreum.example", ""] {
        assert!(parse(uri, &regtest()).is_err(), "{uri:?}");
    }
}

#[test]
fn the_scheme_is_case_insensitive() {
    // Uppercase QR codes: `RAPTOREUM:` parses (RFC 3986), the address keeps
    // its original case.
    let p = parse(&format!("RAPTOREUM:{REGTEST_ADDR}"), &regtest()).expect("uppercase scheme");
    assert_eq!(p.address, REGTEST_ADDR);
    assert_eq!(p.amount, None);
}

#[test]
fn unknown_required_params_and_repeated_amounts_are_rejected() {
    // BIP-21: an unknown `req-…` param invalidates the URI…
    let e = parse(&format!("raptoreum:{REGTEST_ADDR}?req-foo=1"), &regtest())
        .expect_err("unknown required param");
    assert_eq!(
        e,
        "This payment link asks for something this wallet doesn't support"
    );
    // …and a repeated amount is ambiguous between wallets.
    let e = parse(
        &format!("raptoreum:{REGTEST_ADDR}?amount=1&amount=100"),
        &regtest(),
    )
    .expect_err("repeated amount");
    assert_eq!(e, "This payment link has more than one amount");
}

#[test]
fn bad_amount_is_rejected() {
    for amt in ["-1", "1.2.3", "abc", "0", "0.000000001", "999999999999"] {
        assert!(
            parse(
                &format!("raptoreum:{REGTEST_ADDR}?amount={amt}"),
                &regtest()
            )
            .is_err(),
            "{amt}"
        );
    }
}

#[test]
fn extra_params_are_ignored() {
    let p = parse(
        &format!("raptoreum:{REGTEST_ADDR}?message=payday&future=1&conf=6&unknown=zzz"),
        &regtest(),
    )
    .expect("extra params must not fail");
    assert_eq!(p.address, REGTEST_ADDR);
    assert_eq!(p.amount, None);
    assert_eq!(p.label, None);
}

#[test]
fn the_address_must_match_the_chain() {
    // A mainnet address on a regtest wallet: the other network's prefix.
    let e = parse(&format!("raptoreum:{MAINNET_ADDR}"), &regtest()).expect_err("wrong chain");
    assert_eq!(e, "This payment link is for a different Raptoreum network");
    // And the same string is fine on mainnet.
    let ok = parse(&format!("raptoreum:{MAINNET_ADDR}"), &Params::MAINNET).expect("mainnet");
    assert_eq!(ok.address, MAINNET_ADDR);
}

#[test]
fn build_round_trips() {
    let u = build(REGTEST_ADDR, Some("1.25"), Some("coffee and bills")).expect("build");
    assert_eq!(
        u,
        format!("raptoreum:{REGTEST_ADDR}?amount=1.25&label=coffee%20and%20bills")
    );
    let p = parse(&u, &regtest()).expect("round trip");
    assert_eq!(p.amount.as_deref(), Some("1.25"));
    assert_eq!(p.label.as_deref(), Some("coffee and bills"));

    // Minimal build: no query at all.
    assert_eq!(
        build(REGTEST_ADDR, None, None).expect("minimal"),
        format!("raptoreum:{REGTEST_ADDR}")
    );
}
