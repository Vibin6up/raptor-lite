//! `raptoreum:` payment URIs (P5-A3-1, decision 1): parse and build.
//!
//! Shape (BIP-21 style, the RTM name):
//!
//! ```text
//! raptoreum:<address>[?amount=<rtm decimal>&label=<text>]
//! ```
//!
//! P6-V30 (finding 055 item 2): the link's structure is read by the one
//! parser, [`PaymentUri::parse_link`](rl_core::PaymentUri::parse_link) in
//! rl-primitives — the one the `uri` fuzz targets run. Its doc comment
//! gives the answers (scheme case,
//! unknown and `req-` parameters, `message`, repeats, a trailing `?`, bad
//! percent escapes, whitespace). On top, the Send form adds its own rules:
//! - `<address>` (trimmed) is validated with the SAME parser the form uses
//!   (`Address::parse` with the chain's `Params`), so the URI inherits the
//!   mainnet/regtest prefix rule.
//! - `amount` (trimmed; blank = absent) is an RTM amount by the form's own
//!   rule (`rl_core::amount`, ≤ 8 places) and above zero.
//! - `label` (trimmed; blank = absent) is the destination label.
//!   `message` is not shown.
//!
//! Building re-encodes the label; the amount is a plain decimal and passes
//! through unchanged.

use rl_core::{Params, PaymentUri, PaymentUriError};

use super::parse_rtm_to_sats;
use crate::vm::messages;

/// The parsed pieces of a `raptoreum:` URI (address always present and
/// valid; amount/label only when the URI carried them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UriParts {
    /// The destination address (already validated against `params`).
    pub address: String,
    /// The `amount` param as typed (validated RTM decimal, > 0).
    pub amount: Option<String>,
    /// The `label` param (percent-decoded).
    pub label: Option<String>,
}

/// Parse a `raptoreum:` URI against `params` (the chain's address rule):
/// [`PaymentUri::parse_link`], then the form's rules (module doc).
///
/// Returns a user-facing error message — the form shows it under the
/// address field.
pub fn parse(uri: &str, params: &Params) -> Result<UriParts, String> {
    let link = PaymentUri::parse_link(uri).map_err(|e| match e {
        PaymentUriError::NotALink => crate::i18n::tr(messages::LINK_NOT_A_LINK).into_owned(),
        PaymentUriError::NoAddress => crate::i18n::tr(messages::LINK_NO_ADDRESS).into_owned(),
        PaymentUriError::UnknownRequirement(k) => {
            messages::link_unknown_requirement(&k).into_owned()
        }
        PaymentUriError::AmountRepeated => {
            crate::i18n::tr(messages::LINK_AMOUNT_REPEATED).into_owned()
        }
    })?;
    let address = link.address.trim();
    if address.is_empty() {
        return Err(crate::i18n::tr(messages::LINK_NO_ADDRESS).into_owned());
    }
    if let Some(m) = messages::link_address_error(address, params) {
        return Err(m.into_owned());
    }
    let amount = match link.amount.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) => {
            let sats = parse_rtm_to_sats(v)
                .map_err(|_| crate::i18n::tr(messages::LINK_AMOUNT_INVALID).into_owned())?;
            if sats == 0 {
                return Err(crate::i18n::tr(messages::LINK_AMOUNT_ZERO).into_owned());
            }
            Some(v.to_owned())
        }
    };
    let label = link
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned);
    Ok(UriParts {
        address: address.to_owned(),
        amount,
        label,
    })
}

/// Build a `raptoreum:` URI from the form's values (the reverse of
/// [`parse`]). The label is percent-encoded; the amount is a plain
/// decimal (already validated by the form) and passes through.
pub fn build(address: &str, amount: Option<&str>, label: Option<&str>) -> Result<String, String> {
    let mut out = format!("raptoreum:{address}");
    let mut first = true;
    if let Some(a) = amount {
        let a = a.trim();
        if !a.is_empty() {
            out.push_str(&format!("{}amount={a}", if first { "?" } else { "&" }));
            first = false;
        }
    }
    if let Some(l) = label {
        let l = l.trim();
        if !l.is_empty() {
            out.push_str(&format!(
                "{}label={}",
                if first { "?" } else { "&" },
                percent_encode(l)
            ));
        }
    }
    Ok(out)
}

/// Encode the URI-unfriendly bytes of `s` (BIP-21's percent encoding, the
/// unreserved set kept as-is).
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let unreserved =
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '/' | ':');
        if unreserved {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Chain;

    // Fixed key hashes (base58Check strings verified by Address::parse in
    // the tests): mainnet prefix 60 / regtest prefix 140.
    const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
    const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

    fn regtest_addr() -> &'static str {
        REGTEST_ADDR
    }

    fn params(chain: Chain) -> Params {
        match chain {
            Chain::Mainnet => Params::MAINNET,
            Chain::Regtest => Params::REGTEST,
        }
    }

    #[test]
    fn valid_uri_with_all_params() {
        let a = regtest_addr();
        let p = parse(
            &format!("raptoreum:{a}?amount=1.5&label=rent"),
            &params(Chain::Regtest),
        )
        .expect("valid");
        assert_eq!(p.address, a);
        assert_eq!(p.amount.as_deref(), Some("1.5"));
        assert_eq!(p.label.as_deref(), Some("rent"));
    }

    #[test]
    fn bad_scheme_rejected() {
        for uri in ["bitcoin:x", "x", ""] {
            assert!(parse(uri, &params(Chain::Regtest)).is_err(), "{uri}");
        }
    }

    #[test]
    fn scheme_is_case_insensitive() {
        // Uppercase QR codes: the scheme matches case-insensitively, but
        // the address keeps its original case (base58 is case-sensitive).
        for prefix in ["RAPTOREUM:", "Raptoreum:", "raptoreum:"] {
            let p = parse(
                &format!("{prefix}{REGTEST_ADDR}?amount=1.5"),
                &params(Chain::Regtest),
            )
            .unwrap_or_else(|e| panic!("{prefix}{REGTEST_ADDR}: {e}"));
            assert_eq!(p.address, REGTEST_ADDR, "{prefix}");
            assert_eq!(p.amount.as_deref(), Some("1.5"), "{prefix}");
        }
        // A different scheme in another case is still rejected.
        assert!(parse("BITCOIN:x", &params(Chain::Regtest)).is_err());
    }

    #[test]
    fn unknown_required_param_rejected() {
        // BIP-21: an unknown `req-…` param is a condition of the payment
        // we do not understand — the URI is invalid.
        for q in ["req-foo=1", "req-"] {
            let e = parse(
                &format!("raptoreum:{REGTEST_ADDR}?{q}"),
                &params(Chain::Regtest),
            )
            .expect_err(&format!("{q} must fail"));
            assert_eq!(e, messages::LINK_UNKNOWN_REQUIREMENT, "{q}");
        }
        // The required marker is the LITERAL `req-` prefix: `reqConf`
        // (no dash) is just an unknown OPTIONAL param — ignored, like any
        // other unknown.
        assert!(
            parse(
                &format!("raptoreum:{REGTEST_ADDR}?reqConf=6"),
                &params(Chain::Regtest),
            )
            .is_ok(),
            "reqConf (no dash) is optional-unknown: ignored"
        );
    }

    #[test]
    fn repeated_amount_rejected() {
        // `amount=1&amount=100` is ambiguous between wallets — rejected,
        // not silently last-wins.
        let e = parse(
            &format!("raptoreum:{REGTEST_ADDR}?amount=1&amount=100"),
            &params(Chain::Regtest),
        )
        .expect_err("repeated amount");
        assert_eq!(e, messages::LINK_AMOUNT_REPEATED);
        // One amount is fine.
        assert!(
            parse(
                &format!("raptoreum:{REGTEST_ADDR}?amount=1"),
                &params(Chain::Regtest),
            )
            .is_ok()
        );
    }

    /// P6-V30 (finding 055 item 2): the GUI reads links through the one
    /// parser in rl-primitives. A second `amount` is refused even when the
    /// first is blank (this copy used to skip a blank one and take the
    /// second); the GUI trims what it shows and treats a blank as absent.
    #[test]
    fn the_gui_reads_links_through_the_shared_parser() {
        let regtest = params(Chain::Regtest);
        let e = parse(
            &format!("raptoreum:{REGTEST_ADDR}?amount=&amount=5"),
            &regtest,
        )
        .expect_err("two amounts");
        assert_eq!(e, messages::LINK_AMOUNT_REPEATED);
        let p = parse(
            &format!("raptoreum: {REGTEST_ADDR} ?amount=%201.5%20&label=%20rent%20&message=hi"),
            &regtest,
        )
        .expect("spaces are trimmed");
        assert_eq!(p.address, REGTEST_ADDR);
        assert_eq!(p.amount.as_deref(), Some("1.5"));
        assert_eq!(p.label.as_deref(), Some("rent"));
        let p = parse(
            &format!("raptoreum:{REGTEST_ADDR}?amount=&label=%20"),
            &regtest,
        )
        .expect("blank values");
        assert_eq!((p.amount, p.label), (None, None));
        // ".5" is an amount like any other (P6-V30: one amount rule).
        let p = parse(&format!("raptoreum:{REGTEST_ADDR}?amount=.5"), &regtest).expect(".5");
        assert_eq!(p.amount.as_deref(), Some(".5"));
    }

    #[test]
    fn bad_amount_rejected() {
        let a = regtest_addr();
        for amt in ["-1", "1.2.3", "abc", "0", "0.000000001"] {
            assert!(
                parse(
                    &format!("raptoreum:{a}?amount={amt}"),
                    &params(Chain::Regtest),
                )
                .is_err(),
                "{amt}"
            );
        }
    }

    #[test]
    fn extra_params_are_ignored() {
        let a = regtest_addr();
        let p = parse(
            &format!("raptoreum:{a}?message=hello&amount=2&future=1&conf=6&bare"),
            &params(Chain::Regtest),
        )
        .expect("extra params must not fail");
        assert_eq!(p.amount.as_deref(), Some("2"));
        assert_eq!(p.label, None);
    }

    #[test]
    fn label_is_percent_decoded_and_rebuilt() {
        let a = regtest_addr();
        let p = parse(
            &format!("raptoreum:{a}?amount=1.25&label=coffee%20and%20bills"),
            &params(Chain::Regtest),
        )
        .expect("percent label");
        assert_eq!(p.label.as_deref(), Some("coffee and bills"));

        let u = build(a, Some("1.25"), Some("coffee and bills")).expect("build");
        assert_eq!(
            u,
            format!("raptoreum:{a}?amount=1.25&label=coffee%20and%20bills")
        );
        // The round trip returns to the same parts.
        let p2 = parse(&u, &params(Chain::Regtest)).expect("round trip");
        assert_eq!(p2, p);
    }

    #[test]
    fn build_minimal_and_round_trip() {
        let a = regtest_addr();
        assert_eq!(
            build(a, None, None).expect("minimal"),
            format!("raptoreum:{a}")
        );
        let p = parse(
            &build(a, Some("0.5"), Some("x")).expect("b"),
            &params(Chain::Regtest),
        )
        .expect("rt");
        assert_eq!(p.address, a);
        assert_eq!(p.amount.as_deref(), Some("0.5"));
        assert_eq!(p.label.as_deref(), Some("x"));
    }

    #[test]
    fn address_must_match_the_chain() {
        // Mainnet address in a regtest URI: the other network's prefix.
        let e = parse(
            &format!("raptoreum:{MAINNET_ADDR}"),
            &params(Chain::Regtest),
        )
        .expect_err("wrong chain");
        assert_eq!(e, messages::LINK_ADDRESS_OTHER_NETWORK);
    }
}
