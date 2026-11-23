//! Two-step unlock (2FA): the authenticator code (Fable 066, card P6-V16a).
//!
//! RFC 6238 TOTP over RFC 4226 HOTP: HMAC-SHA1, 6 digits, 30-second steps
//! (what Google Authenticator, Aegis, Authy, Microsoft Authenticator and
//! 1Password expect by default). HMAC-SHA1 comes from `bitcoin::hashes`, already
//! in the tree; Base32 (RFC 4648) and the URI escaping are written here.
//!
//! Pure and unwired in V16a: later cards keep the secret inside the vault, store
//! the last accepted step and the wrong-code counter, and call [`verify_after`]
//! from `unlock`. Nothing here logs; [`TotpSecret`] wipes itself on drop and its
//! `Debug` never prints the bytes.

use bitcoin::hashes::hmac::{Hmac, HmacEngine};
use bitcoin::hashes::{Hash, HashEngine, sha1};
use rand::TryRng;
use rand::rngs::SysRng;
use zeroize::{Zeroize, Zeroizing};

/// Digits in a code (RFC 6238 default for authenticator apps).
pub const DIGITS: u32 = 6;
/// Seconds per time step.
pub const STEP_SECS: u64 = 30;
/// Secret length in bytes (the RFC 4226 recommended 160 bits).
pub const SECRET_LEN: usize = 20;
/// Largest PC-clock vs latest-block-time gap that still counts as "clock right".
pub const CLOCK_TOLERANCE_SECS: u64 = 120;
/// Steps accepted either side of the current one.
pub const WINDOW_STEPS: u64 = 1;

const MODULUS: u32 = 1_000_000; // 10^DIGITS
const ISSUER_ESCAPED: &str = "Raptor%20Lite";
const B32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// A TOTP failure that is not "wrong code".
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TotpError {
    /// The OS random generator failed.
    #[error("the system random generator failed")]
    CspRng,
    /// Not RFC 4648 Base32.
    #[error("not a valid setup key")]
    BadBase32,
    /// Decoded to the wrong number of bytes.
    #[error("the setup key has the wrong length")]
    BadLength,
}

/// The shared authenticator secret: 20 bytes, wiped on drop.
#[derive(Clone)]
pub struct TotpSecret([u8; SECRET_LEN]);

impl TotpSecret {
    /// 20 fresh bytes from the OS generator (`rand::rngs::SysRng`, as the
    /// mnemonic generator in rl-wallet).
    #[inline]
    pub fn generate() -> Result<Self, TotpError> {
        let mut s = Self([0u8; SECRET_LEN]);
        SysRng
            .try_fill_bytes(&mut s.0)
            .map_err(|_| TotpError::CspRng)?;
        Ok(s)
    }

    /// Rebuild from stored bytes (the vault record).
    #[inline]
    #[must_use]
    pub fn from_bytes(bytes: [u8; SECRET_LEN]) -> Self {
        Self(bytes)
    }

    /// The raw bytes, for storing inside the vault.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; SECRET_LEN] {
        &self.0
    }

    /// Parse a Base32 setup key (case and spaces ignored; see [`base32_decode`]).
    #[inline]
    pub fn from_base32(s: &str) -> Result<Self, TotpError> {
        let bytes = base32_decode(s).ok_or(TotpError::BadBase32)?;
        let arr: [u8; SECRET_LEN] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| TotpError::BadLength)?;
        Ok(Self(arr))
    }

    /// The secret as upper-case Base32, no padding (32 characters).
    #[inline]
    #[must_use]
    pub fn to_base32(&self) -> Zeroizing<String> {
        base32_encode(&self.0)
    }

    /// The setup key as shown to the user: Base32 in groups of four.
    #[inline]
    #[must_use]
    pub fn display_key(&self) -> Zeroizing<String> {
        group_fours(&self.to_base32())
    }

    /// The QR content (Fable 066): `otpauth://totp/Raptor%20Lite:<wallet name>?secret=<BASE32>&issuer=Raptor%20Lite&algorithm=SHA1&digits=6&period=30`,
    /// the wallet name percent-encoded.
    ///
    /// P6-V17-F1 (review B): the buffer is reserved once at its final
    /// length (the escaped name is built first), so it never grows after
    /// the secret is in it: a reallocation would free a copy of the secret
    /// that `Zeroizing` never wipes.
    #[inline]
    #[must_use]
    pub fn otpauth_uri(&self, wallet_name: &str) -> Zeroizing<String> {
        const PREFIX: &str = "otpauth://totp/";
        const SECRET: &str = "?secret=";
        const ISSUER: &str = "&issuer=";
        const TAIL: &str = "&algorithm=SHA1&digits=6&period=30";
        let name = percent_encode(wallet_name);
        let b32 = self.to_base32();
        let len = PREFIX.len()
            + 2 * ISSUER_ESCAPED.len()
            + 1
            + name.len()
            + SECRET.len()
            + b32.len()
            + ISSUER.len()
            + TAIL.len();
        let mut uri = Zeroizing::new(String::with_capacity(len));
        uri.push_str(PREFIX);
        uri.push_str(ISSUER_ESCAPED);
        uri.push(':');
        uri.push_str(&name);
        uri.push_str(SECRET);
        uri.push_str(&b32);
        uri.push_str(ISSUER);
        uri.push_str(ISSUER_ESCAPED);
        uri.push_str(TAIL);
        uri
    }

    /// The code for `step` (0..999_999; show it zero-padded to 6 digits).
    #[inline]
    #[must_use]
    pub fn code_at_step(&self, step: u64) -> u32 {
        hotp(&self.0, step) % MODULUS
    }
}

impl Drop for TotpSecret {
    #[inline]
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl core::fmt::Debug for TotpSecret {
    #[inline]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TotpSecret(..)")
    }
}

/// RFC 4226 HOTP before the decimal reduction: HMAC-SHA1(key, counter as 8
/// big-endian bytes), dynamic truncation, top bit cleared (a 31-bit value).
#[inline]
#[must_use]
pub fn hotp(key: &[u8], counter: u64) -> u32 {
    let mut engine = HmacEngine::<sha1::Hash>::new(key);
    engine.input(&counter.to_be_bytes());
    let mac = Zeroizing::new(Hmac::<sha1::Hash>::from_engine(engine).to_byte_array());
    let off = usize::from(mac[19] & 0x0f);
    u32::from_be_bytes([mac[off] & 0x7f, mac[off + 1], mac[off + 2], mac[off + 3]])
}

/// The time step for a Unix time (T0 = 0, X = 30 s).
#[inline]
#[must_use]
pub fn step_at(unix_secs: u64) -> u64 {
    unix_secs / STEP_SECS
}

/// A code as typed: exactly six ASCII digits once ASCII whitespace is removed
/// ("123 456" is fine). `None` for anything else.
fn parse_code(code: &str) -> Option<u32> {
    let mut v: u32 = 0;
    let mut n = 0u32;
    for b in code.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if !b.is_ascii_digit() || n == DIGITS {
            return None;
        }
        v = v * 10 + u32::from(b - b'0');
        n += 1;
    }
    (n == DIGITS).then_some(v)
}

/// 1 when `a == b`, else 0, without a data-dependent branch.
fn ct_eq_u32(a: u32, b: u32) -> u64 {
    let diff = u64::from(core::hint::black_box(a ^ b));
    // diff != 0 ⇒ wrapping_neg sets the top bit.
    1 ^ (diff.wrapping_neg() >> 63)
}

/// Check `code` at `unix_secs` against the current step and one either side.
/// Returns the step that matched (store it as the last accepted step), or
/// `None`. Every candidate step is computed and compared in constant time.
/// Use [`verify_after`] to refuse replays.
#[inline]
#[must_use]
pub fn verify(secret: &TotpSecret, code: &str, unix_secs: u64) -> Option<u64> {
    verify_after(secret, code, unix_secs, None)
}

/// [`verify`] that also refuses any step ≤ `last_accepted` (a code already
/// used, or an older one, cannot be used again). Returns the matched step.
#[inline]
#[must_use]
pub fn verify_after(
    secret: &TotpSecret,
    code: &str,
    unix_secs: u64,
    last_accepted: Option<u64>,
) -> Option<u64> {
    let typed = parse_code(code)?;
    let now = step_at(unix_secs);
    let mut matched: Option<u64> = None;
    for step in now.saturating_sub(WINDOW_STEPS)..=now.saturating_add(WINDOW_STEPS) {
        let hit = ct_eq_u32(secret.code_at_step(step), typed);
        // Later steps overwrite earlier ones, so the newest matching step wins.
        if hit == 1 && is_fresh_step(step, last_accepted) {
            matched = Some(step);
        }
    }
    matched
}

/// True when `step` is newer than the last accepted step (replay guard).
#[inline]
#[must_use]
pub fn is_fresh_step(step: u64, last_accepted: Option<u64>) -> bool {
    last_accepted.is_none_or(|last| step > last)
}

/// True when the PC clock and the latest block time differ by more than
/// [`CLOCK_TOLERANCE_SECS`] (two minutes): show "Check this computer's date
/// and time" instead of "Wrong code" (later card: `CoreError::ClockOff`).
#[inline]
#[must_use]
pub fn clock_off(pc_unix_secs: u64, latest_block_unix_secs: u64) -> bool {
    pc_unix_secs.abs_diff(latest_block_unix_secs) > CLOCK_TOLERANCE_SECS
}

/// RFC 4648 Base32, upper case, no padding.
#[inline]
#[must_use]
pub fn base32_encode(data: &[u8]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(data.len().div_ceil(5) * 8));
    let mut buf: u64 = 0;
    let mut bits = 0u32;
    for &b in data {
        buf = (buf << 8) | u64::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(B32_ALPHABET[((buf >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(
            B32_ALPHABET[((buf << (5 - bits)) & 31) as usize],
        ));
    }
    buf.zeroize();
    out
}

/// RFC 4648 Base32 decode. Lower case, ASCII spaces and trailing `=` padding
/// are accepted; any other character, an impossible length (1, 3 or 6
/// characters in the last group) or non-zero leftover bits give `None`.
#[inline]
#[must_use]
pub fn base32_decode(s: &str) -> Option<Zeroizing<Vec<u8>>> {
    let trimmed = s.trim_end_matches(|c: char| c == '=' || c.is_ascii_whitespace());
    let mut out = Zeroizing::new(Vec::with_capacity(trimmed.len() * 5 / 8));
    let mut buf: u64 = 0;
    let mut bits = 0u32;
    let mut count = 0usize;
    for c in trimmed.bytes().filter(|c| *c != b' ') {
        let v = match c.to_ascii_uppercase() {
            u @ b'A'..=b'Z' => u - b'A',
            d @ b'2'..=b'7' => d - b'2' + 26,
            _ => return None,
        };
        buf = (buf << 5) | u64::from(v);
        bits += 5;
        count += 1;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    let leftover = buf & ((1u64 << bits) - 1);
    buf.zeroize();
    if matches!(count % 8, 1 | 3 | 6) || leftover != 0 {
        return None;
    }
    Some(out)
}

/// `s` in groups of four separated by single spaces ("ABCD EFGH IJ").
#[inline]
#[must_use]
pub fn group_fours(s: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(s.len() + s.len() / 4));
    for (i, c) in s.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// Percent-encode everything but the RFC 3986 unreserved characters
/// (`A-Z a-z 0-9 - . _ ~`), byte by byte over UTF-8, upper-case hex.
fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 Appendix B / RFC 4226 Appendix D: ASCII "12345678901234567890".
    const RFC_KEY: [u8; 20] = *b"12345678901234567890";

    fn rfc_secret() -> TotpSecret {
        TotpSecret::from_bytes(RFC_KEY)
    }

    fn code6(secret: &TotpSecret, step: u64) -> String {
        format!("{:06}", secret.code_at_step(step))
    }

    #[test]
    fn rfc4226_hotp_vectors() {
        // Appendix D: the truncated 31-bit value and the 6-digit HOTP.
        let truncated = [
            1284755224u32,
            1094287082,
            137359152,
            1726969429,
            1640338314,
            868254676,
            1918287922,
            82162583,
            673399871,
            645520489,
        ];
        let codes = [
            "755224", "287082", "359152", "969429", "338314", "254676", "287922", "162583",
            "399871", "520489",
        ];
        for (c, (t, code)) in truncated.iter().zip(codes).enumerate() {
            assert_eq!(hotp(&RFC_KEY, c as u64), *t, "counter {c}");
            assert_eq!(code6(&rfc_secret(), c as u64), code, "counter {c}");
        }
    }

    #[test]
    fn rfc6238_sha1_vectors_8_and_6_digits() {
        // (time, 8-digit TOTP from Appendix B, its 6-digit truncation).
        let v: [(u64, &str, &str); 6] = [
            (59, "94287082", "287082"),
            (1_111_111_109, "07081804", "081804"),
            (1_111_111_111, "14050471", "050471"),
            (1_234_567_890, "89005924", "005924"),
            (2_000_000_000, "69279037", "279037"),
            (20_000_000_000, "65353130", "353130"),
        ];
        let s = rfc_secret();
        for (t, eight, six) in v {
            let step = step_at(t);
            assert_eq!(
                format!("{:08}", hotp(&RFC_KEY, step) % 100_000_000),
                eight,
                "t={t}"
            );
            assert_eq!(code6(&s, step), six, "t={t}");
            assert_eq!(verify(&s, six, t), Some(step), "t={t}");
        }
    }

    #[test]
    fn leading_zero_code_verifies_and_short_forms_do_not() {
        let s = rfc_secret();
        let t = 1_234_567_890; // code 005924
        assert_eq!(verify(&s, "005924", t), Some(step_at(t)));
        assert_eq!(verify(&s, "005 924", t), Some(step_at(t)));
        assert_eq!(verify(&s, "5924", t), None);
        assert_eq!(verify(&s, "05924", t), None);
        assert_eq!(verify(&s, "0005924", t), None);
        assert_eq!(verify(&s, "00592a", t), None);
        assert_eq!(verify(&s, "", t), None);
    }

    #[test]
    fn window_accepts_one_step_either_side_refuses_two() {
        let s = rfc_secret();
        let now = 1_700_000_015u64;
        let n = step_at(now);
        for (offset, ok) in [(-2i64, false), (-1, true), (0, true), (1, true), (2, false)] {
            let step = n.checked_add_signed(offset).unwrap();
            let got = verify(&s, &code6(&s, step), now);
            if ok {
                assert_eq!(got, Some(step), "offset {offset}");
            } else {
                assert_eq!(got, None, "offset {offset}");
            }
        }
    }

    #[test]
    fn window_at_step_zero_does_not_underflow() {
        let s = rfc_secret();
        assert_eq!(verify(&s, &code6(&s, 0), 5), Some(0));
        assert_eq!(verify(&s, &code6(&s, 1), 5), Some(1));
        assert_eq!(verify(&s, &code6(&s, 2), 5), None);
    }

    #[test]
    fn replay_of_an_accepted_step_is_refused() {
        let s = rfc_secret();
        let now = 1_700_000_015u64;
        let code = code6(&s, step_at(now));
        let first = verify_after(&s, &code, now, None).unwrap();
        assert_eq!(first, step_at(now));
        // Same code again, same or a later moment still inside the window.
        assert_eq!(verify_after(&s, &code, now, Some(first)), None);
        assert_eq!(verify_after(&s, &code, now + STEP_SECS, Some(first)), None);
        // An older (previous-step) code after a newer one was accepted.
        let prev = code6(&s, first - 1);
        assert_eq!(verify_after(&s, &prev, now, Some(first)), None);
        // The next step's code is fresh.
        let next = code6(&s, first + 1);
        assert_eq!(
            verify_after(&s, &next, now + STEP_SECS, Some(first)),
            Some(first + 1)
        );
        assert!(is_fresh_step(5, None));
        assert!(is_fresh_step(5, Some(4)));
        assert!(!is_fresh_step(5, Some(5)));
        assert!(!is_fresh_step(4, Some(5)));
    }

    #[test]
    fn wrong_code_is_refused() {
        let s = rfc_secret();
        let now = 1_700_000_015u64;
        let good = s.code_at_step(step_at(now));
        let bad = format!("{:06}", (good + 1) % MODULUS);
        assert_eq!(verify(&s, &bad, now), None);
    }

    #[test]
    fn rfc4648_base32_vectors() {
        // RFC 4648 §10, padding stripped (we emit none) and with it (accepted).
        let v = [
            ("", ""),
            ("f", "MY======"),
            ("fo", "MZXQ===="),
            ("foo", "MZXW6==="),
            ("foob", "MZXW6YQ="),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI======"),
        ];
        for (plain, padded) in v {
            let bare = padded.trim_end_matches('=');
            assert_eq!(base32_encode(plain.as_bytes()).as_str(), bare, "{plain}");
            assert_eq!(base32_decode(bare).unwrap().as_slice(), plain.as_bytes());
            assert_eq!(base32_decode(padded).unwrap().as_slice(), plain.as_bytes());
            assert_eq!(
                base32_decode(&bare.to_ascii_lowercase())
                    .unwrap()
                    .as_slice(),
                plain.as_bytes()
            );
        }
    }

    #[test]
    fn base32_rejects_bad_input() {
        assert!(base32_decode("MZXW1").is_none()); // '1' not in the alphabet
        assert!(base32_decode("M").is_none()); // impossible length
        assert!(base32_decode("MZX").is_none()); // impossible length
        assert!(base32_decode("MZXW6Y").is_none()); // impossible length
        assert_eq!(base32_decode("MY").unwrap().as_slice(), b"f");
        assert!(base32_decode("MZ").is_none()); // non-zero leftover bits
        assert!(base32_decode("M7").is_none()); // non-zero leftover bits
        assert_eq!(
            TotpSecret::from_base32("MZXW6").unwrap_err(),
            TotpError::BadLength
        );
        assert_eq!(
            TotpSecret::from_base32("!!").unwrap_err(),
            TotpError::BadBase32
        );
    }

    #[test]
    fn base32_round_trips_all_lengths_and_secret() {
        for len in 0..=41usize {
            let data: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(97) ^ 0xa5)
                .collect();
            let enc = base32_encode(&data);
            assert!(!enc.contains('='));
            assert_eq!(
                base32_decode(&enc).unwrap().as_slice(),
                data.as_slice(),
                "len {len}"
            );
        }
        let s = TotpSecret::generate().unwrap();
        let b32 = s.to_base32();
        assert_eq!(b32.len(), 32);
        assert_eq!(
            TotpSecret::from_base32(&b32).unwrap().as_bytes(),
            s.as_bytes()
        );
        assert_eq!(
            TotpSecret::from_base32(&s.display_key())
                .unwrap()
                .as_bytes(),
            s.as_bytes()
        );
        // Two draws differ (20 bytes from the OS generator).
        assert_ne!(TotpSecret::generate().unwrap().as_bytes(), s.as_bytes());
    }

    #[test]
    fn display_key_groups_in_fours() {
        let s = rfc_secret();
        let b32 = s.to_base32();
        assert_eq!(b32.as_str(), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(
            s.display_key().as_str(),
            "GEZD GNBV GY3T QOJQ GEZD GNBV GY3T QOJQ"
        );
        assert_eq!(group_fours("ABCDEFGHIJ").as_str(), "ABCD EFGH IJ");
        assert_eq!(group_fours("").as_str(), "");
    }

    #[test]
    fn otpauth_uri_matches_finding_and_escapes_name() {
        let s = rfc_secret();
        assert_eq!(
            s.otpauth_uri("main").as_str(),
            "otpauth://totp/Raptor%20Lite:main?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ\
             &issuer=Raptor%20Lite&algorithm=SHA1&digits=6&period=30"
        );
        assert_eq!(
            s.otpauth_uri("My Wallet & Co: é").as_str(),
            "otpauth://totp/Raptor%20Lite:My%20Wallet%20%26%20Co%3A%20%C3%A9\
             ?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ\
             &issuer=Raptor%20Lite&algorithm=SHA1&digits=6&period=30"
        );
    }

    /// P6-V17-F1 (review B): the URI buffer is reserved once at its final
    /// size, so it never grows (and leaves an unwiped copy of the secret in
    /// freed memory) after the secret is in it — even for a long non-ASCII
    /// name whose escaped form is three times its bytes.
    #[test]
    fn otpauth_uri_is_reserved_once_for_a_long_non_ascii_name() {
        let s = rfc_secret();
        let name = "\u{e9}".repeat(64);
        let uri = s.otpauth_uri(&name);
        assert!(uri.contains(&"%C3%A9".repeat(64)), "the name is escaped");
        assert!(uri.contains("?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&"));
        assert_eq!(
            uri.capacity(),
            uri.len(),
            "reserved at the final size: the buffer never grew"
        );
    }

    #[test]
    fn clock_check_two_minutes() {
        let block = 1_700_000_000u64;
        assert!(!clock_off(block + 119, block));
        assert!(!clock_off(block - 119, block));
        assert!(!clock_off(block + 120, block));
        assert!(clock_off(block + 121, block));
        assert!(clock_off(block - 121, block));
        assert!(clock_off(block + 7200, block));
    }

    #[test]
    fn debug_never_prints_secret() {
        let s = rfc_secret();
        let d = format!("{s:?}");
        assert_eq!(d, "TotpSecret(..)");
        assert!(!d.contains("GEZD"));
    }
}
