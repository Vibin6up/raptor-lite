//! Amounts: the coin unit, the one decimal parser and the formatters
//! (P6-V30, finding 068 item 1).
//!
//! Every amount the wallet reads or prints goes through here: the GUI's Send
//! box (RTM and fiat), the asset Send form, payment links, and the CLI's
//! `--amount`. rl-core re-exports this module as `rl_core::amount`. Outside
//! tests, `100_000_000` is written only in this file (`cargo xtask
//! amount-literals` checks it), so the copies cannot drift apart again. The
//! same check keeps the dust limit's `546` out of the code: it is derived
//! once, as `rl_wallet::coinselect::DUST_P2PKH`, from the fee policy.
//!
//! An amount is a fixed-point count of 10^-8 units: satoshis for RTM, base
//! units for an asset (Core keeps asset amounts on the same `COIN` grid).

/// Base units per whole coin: 1 RTM = 100,000,000 sat (Core's `COIN`).
/// Asset amounts use the same grid.
pub const COIN: u64 = 100_000_000;

/// [`COIN`] as an `i64`, for the signed amounts (asset balances and Core's
/// `nAmount`).
pub const COIN_I64: i64 = COIN as i64;

/// Fraction digits of one coin (`COIN` = 10^`DECIMALS`).
pub const DECIMALS: u8 = 8;

/// Why an amount's text was refused. Each caller words it (the GUI's field
/// line, the CLI's error); what is accepted is decided here only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmountError {
    /// Nothing to read: `""`, `"."`, only spaces.
    Empty,
    /// Not `digits[.digits]`: `"1,5"`, `"1e3"`, `"-1"`, `"+1"`, `"1.2.3"`.
    NotANumber,
    /// More fraction digits than allowed (the value is the limit).
    TooManyDecimals(u8),
    /// Beyond what the amount type holds.
    TooLarge,
}

/// Read a decimal amount into 10^-8 units, allowing at most `decimals`
/// fraction digits (an asset's own; at most [`DECIMALS`]).
///
/// The rule every entry point shares: surrounding whitespace is dropped,
/// then the text is `digits`, `digits.`, `.digits` or `digits.digits`
/// (ASCII digits only: no sign, no thousands separator, no exponent).
/// `".5"` is half a coin. The result is checked, never wrapped: a value past
/// `u128` is [`AmountError::TooLarge`]; callers narrow it to their own type
/// with the same error.
pub fn parse_units(text: &str, decimals: u8) -> Result<u128, AmountError> {
    let s = text.trim();
    let (int_part, frac_part) = s.split_once('.').unwrap_or((s, ""));
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(AmountError::Empty);
    }
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if !digits(int_part) || !digits(frac_part) {
        return Err(AmountError::NotANumber);
    }
    let decimals = decimals.min(DECIMALS);
    if frac_part.len() > usize::from(decimals) {
        return Err(AmountError::TooManyDecimals(decimals));
    }
    let int: u128 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().map_err(|_| AmountError::TooLarge)?
    };
    // At most 8 ASCII digits, padded to 8: always fits.
    let frac: u128 = format!("{frac_part:0<8}").parse().unwrap_or(0);
    int.checked_mul(u128::from(COIN))
        .and_then(|v| v.checked_add(frac))
        .ok_or(AmountError::TooLarge)
}

/// Read an RTM amount into satoshis (`"1.5"` → 150,000,000): [`parse_units`]
/// with 8 decimals, at most `u64::MAX` sat.
pub fn parse(text: &str) -> Result<u64, AmountError> {
    let units = parse_units(text, DECIMALS)?;
    u64::try_from(units).map_err(|_| AmountError::TooLarge)
}

/// Read an asset amount into base units: [`parse_units`] with the asset's
/// decimals, at most `i64::MAX` (Core's `CAmount`).
pub fn parse_i64(text: &str, decimals: u8) -> Result<i64, AmountError> {
    let units = parse_units(text, decimals)?;
    i64::try_from(units).map_err(|_| AmountError::TooLarge)
}

/// `units` as a plain decimal, trailing zeros trimmed, no grouping — the
/// text an amount box holds (`150_000_000` → `"1.5"`, `1` → `"0.00000001"`,
/// `100_000_000_000` → `"1000"`).
#[must_use]
pub fn format(units: u64) -> String {
    format_units(units, DECIMALS, false)
}

/// `units` for reading: thousands grouped, trailing zeros trimmed
/// (`100_050_000_000` → `"1,000.5"`).
#[must_use]
pub fn format_grouped(units: u64) -> String {
    format_units(units, DECIMALS, true)
}

/// `units` (10^-8 grid) with at most `decimals` fraction digits — further
/// digits are cut, not rounded (Core's integer display) — and trailing
/// zeros trimmed; the whole part grouped when `grouped`
/// (`1_250_000_000`, 2 → `"12.5"`; `12_500_000`, 2 → `"0.12"`).
#[must_use]
pub fn format_units(units: u64, decimals: u8, grouped: bool) -> String {
    let whole = units / COIN;
    let mut out = if grouped {
        group_digits(whole)
    } else {
        whole.to_string()
    };
    let kept = fraction(units, decimals);
    let kept = kept.trim_end_matches('0');
    if !kept.is_empty() {
        out.push('.');
        out.push_str(kept);
    }
    out
}

/// `units` with exactly `decimals` fraction digits (cut, not rounded), no
/// grouping, no dot at 0 decimals — the CLI's columns (`50_000_000`, 8 →
/// `"0.50000000"`; `1_250_000_000`, 2 → `"12.50"`).
#[must_use]
pub fn format_fixed(units: u64, decimals: u8) -> String {
    let whole = units / COIN;
    let kept = fraction(units, decimals);
    if kept.is_empty() {
        whole.to_string()
    } else {
        format!("{whole}.{kept}")
    }
}

/// The first `decimals` (at most 8) fraction digits of `units`.
fn fraction(units: u64, decimals: u8) -> String {
    let mut digits = format!("{:08}", units % COIN);
    digits.truncate(usize::from(decimals.min(DECIMALS)));
    digits
}

/// Thousands-separate a non-negative integer: `1458817` → `"1,458,817"`
/// (Rust's format strings have no grouping flag).
#[must_use]
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_the_shared_rule() {
        use AmountError::{Empty, NotANumber, TooLarge, TooManyDecimals};
        let rows: [(&str, Result<u64, AmountError>); 16] = [
            ("1", Ok(COIN)),
            ("1.", Ok(COIN)),
            (".5", Ok(COIN / 2)),
            (" 1 ", Ok(COIN)),
            ("0.00000001", Ok(1)),
            ("0.123456789", Err(TooManyDecimals(8))),
            ("1,5", Err(NotANumber)),
            ("1e3", Err(NotANumber)),
            ("-1", Err(NotANumber)),
            ("+1", Err(NotANumber)),
            ("1.2.3", Err(NotANumber)),
            ("", Err(Empty)),
            (".", Err(Empty)),
            ("184467440737.09551615", Ok(u64::MAX)),
            ("184467440737.09551616", Err(TooLarge)),
            ("999999999999999999999999999999999999999", Err(TooLarge)),
        ];
        for (input, want) in rows {
            assert_eq!(parse(input), want, "{input:?}");
        }
    }

    #[test]
    fn decimals_limit_the_fraction() {
        assert_eq!(parse_i64("12.5", 2), Ok(1_250_000_000));
        assert_eq!(parse_i64("12.55", 1), Err(AmountError::TooManyDecimals(1)));
        assert_eq!(parse_i64("1.5", 0), Err(AmountError::TooManyDecimals(0)));
        assert_eq!(parse_i64("7", 0), Ok(7 * COIN_I64));
        // An asset cannot claim more digits than the grid has.
        assert_eq!(
            parse_units("1.123456789", 12),
            Err(AmountError::TooManyDecimals(8))
        );
        assert_eq!(parse_i64("92233720368.54775807", 8), Ok(i64::MAX));
        assert_eq!(
            parse_i64("92233720368.54775808", 8),
            Err(AmountError::TooLarge)
        );
    }

    #[test]
    fn formats_trim_group_and_cut() {
        assert_eq!(format(0), "0");
        assert_eq!(format(1), "0.00000001");
        assert_eq!(format(150_000_000), "1.5");
        assert_eq!(format(100_000 * COIN), "100000");
        assert_eq!(format_grouped(100_050_000_000), "1,000.5");
        assert_eq!(format_grouped(u64::MAX), "184,467,440,737.09551615");
        assert_eq!(format_units(12_500_000, 2, true), "0.12");
        assert_eq!(format_units(1, 2, true), "0");
        assert_eq!(format_units(123_000_000_000, 0, true), "1,230");
        assert_eq!(format_fixed(0, 8), "0.00000000");
        assert_eq!(format_fixed(50_000_000, 8), "0.50000000");
        assert_eq!(format_fixed(1_250_000_000, 2), "12.50");
        assert_eq!(format_fixed(1_299_000_000, 0), "12");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_458_817), "1,458,817");
    }

    #[test]
    fn format_and_parse_round_trip() {
        for sats in [0, 1, 10, 99_999_999, COIN, 123_456_789, u64::MAX] {
            assert_eq!(parse(&format(sats)), Ok(sats), "{sats}");
        }
    }
}
