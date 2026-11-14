//! `raptoreum:` payment URIs (P5-A3-1, decision 1): parse and build.
//!
//! Shape (BIP-21 style, the RTM name):
//!
//! ```text
//! raptoreum:<address>[?amount=<rtm decimal>&label=<text>]
//! ```
//!
//! - The scheme is exactly `raptoreum:` — matched **case-insensitively**
//!   (RFC 3986: schemes are case-insensitive; uppercase QR codes are
//!   common), but the address part keeps its original case (base58 is
//!   case-sensitive). Anything else is rejected, never guessed.
//! - `<address>` is validated with the SAME parser the form uses
//!   (`Address::parse` with the chain's `Params`), so the URI inherits the
//!   mainnet/regtest prefix rule.
//! - `amount` is a plain RTM decimal (the form's own rules, ×10^8, ≤ 8
//!   places, > 0) and may appear at most ONCE — a repeated `amount` is
//!   ambiguous between wallets (one may take the first, another the last)
//!   and is rejected. `label` is the destination label.
//! - Unknown **optional** params are ignored — a payer's wallet may add
//!   fields we do not know. Unknown **required** params (`req-…`, BIP-21)
//!   are NOT ignored: the payer states a condition of the payment we do
//!   not understand, so the URI is invalid.
//!
//! Values are percent-decoded (`%20` → space). Building re-encodes the
//! label; the amount is a plain decimal and passes through unchanged.

use rl_core::Address;
use rl_core::Params;

use super::parse_rtm_to_sats;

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

/// Parse a `raptoreum:` URI against `params` (the chain's address rule).
///
/// Returns a user-facing error message — the form shows it under the
/// address field.
pub fn parse(uri: &str, params: &Params) -> Result<UriParts, String> {
    const SCHEME: &str = "raptoreum:";
    // Case-insensitive scheme match (RFC 3986 / uppercase QR codes); the
    // tail keeps the address's original case.
    let Some(prefix) = uri.get(..SCHEME.len()) else {
        return Err("Not a raptoreum: URI".to_owned());
    };
    if !prefix.eq_ignore_ascii_case(SCHEME) {
        return Err("Not a raptoreum: URI".to_owned());
    }
    let tail = &uri[SCHEME.len()..];
    let (addr_part, query) = match tail.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (tail, None),
    };
    let address = addr_part.trim();
    if address.is_empty() {
        return Err("The URI has no address".to_owned());
    }
    let addr =
        Address::parse(address, params).map_err(|e| format!("Invalid address in URI: {e}"))?;
    let mut amount: Option<String> = None;
    let mut label: Option<String> = None;
    if let Some(q) = query {
        for kv in q.split('&') {
            if kv.is_empty() {
                continue;
            }
            let Some((k, v)) = kv.split_once('=') else {
                // A bare flag (no `=`): an unknown required param is still
                // invalid; any other bare flag is ignored.
                if kv.starts_with("req-") {
                    return Err(format!("Unknown required parameter: {kv}"));
                }
                continue;
            };
            // BIP-21: an unknown REQUIRED param (the `req-` prefix) makes
            // the URI invalid — a condition of the payment we do not
            // understand. Unknown optional params are ignored.
            if k.starts_with("req-") {
                return Err(format!("Unknown required parameter: {k}"));
            }
            let v = percent_decode(v);
            match k {
                "amount" => {
                    if amount.is_some() {
                        // A repeated amount is ambiguous between wallets —
                        // reject it rather than silently taking one.
                        return Err("The amount parameter is repeated".to_owned());
                    }
                    let v = v.trim();
                    if v.is_empty() {
                        continue;
                    }
                    let sats = parse_rtm_to_sats(v).map_err(|e| format!("Bad URI amount: {e}"))?;
                    if sats == 0 {
                        return Err("Bad URI amount: must be more than zero".to_owned());
                    }
                    amount = Some(v.to_owned());
                }
                "label" => {
                    let v = v.trim().to_owned();
                    label = (!v.is_empty()).then_some(v);
                }
                _ => { /* unknown optional param: ignored */ }
            }
        }
    }
    let _ = addr; // validated above; the string form is what the form wants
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

/// Decode `%XX` sequences (BIP-21's percent encoding) at the byte level
/// (UTF-8 survives intact); everything else passes through. Bad escape
/// bytes stay as-is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16);
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(hi as u8 * 16 + lo as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
            assert!(e.contains("required"), "{q}: {e}");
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
        assert!(e.contains("repeated"), "{e}");
        // One amount is fine.
        assert!(
            parse(
                &format!("raptoreum:{REGTEST_ADDR}?amount=1"),
                &params(Chain::Regtest),
            )
            .is_ok()
        );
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
        // Mainnet address in a regtest URI: invalid prefix.
        let e = parse(
            &format!("raptoreum:{MAINNET_ADDR}"),
            &params(Chain::Regtest),
        )
        .expect_err("wrong chain");
        assert!(e.contains("Invalid address"), "{e}");
    }
}
