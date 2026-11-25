//! Addresses, WIF private keys and the payment-URI shape per spec
//! 13-hd-wallets (prefixes live in [`crate::network::AddressPrefix`]).
//!
//! An address is either base58Check (P2PKH / P2SH) or bech32 (witness
//! program). Encoding/decoding needs the chain's prefixes, so every
//! serializing API takes a [`crate::network::Params`]. WIF layout:
//! `wif prefix (1) ‖ key (32) ‖ [0x01 compressed] ‖ checksum (4)`.
//!
//! Prefixes (Core `chainparams.cpp` @ 458a069, ADR-0004): mainnet P2PKH 60 /
//! P2SH 16 / WIF 128; regtest P2PKH 140 / P2SH 19 / WIF 239. The bech32 HRP
//! (`rtm` / `bcrt`) is a frozen placeholder — RTM Core defines none
//! (No-SegWit; ADR-0004).
//! P1-B2 implements the behaviour; this file freezes the shapes.

use std::fmt;

use crate::encoding::DecodeError;
use crate::hash::Hash160;
use crate::network::Params;

/// A spendable address in one of its three families (spec 13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// Pay-to-public-key-hash (base58Check; prefix 60 mainnet / 140 regtest).
    P2pkh(Hash160),
    /// Pay-to-script-hash (base58Check; prefix 16 mainnet / 19 regtest).
    P2sh(Hash160),
    /// Bech32 witness program (HRP `rtm` mainnet / `bcrt` regtest).
    /// Dormant on RTM (No-SegWit — ADR-0004): the HRP values are frozen
    /// placeholders, not Core constants.
    Bech32 {
        /// The human-readable part (from the chain's [`crate::network::AddressPrefix::bech32`]).
        hrp: String,
        /// The witness program bytes (length encodes the key kind).
        program: Vec<u8>,
    },
}

impl Address {
    /// Build a P2PKH address from a 160-bit key hash.
    pub fn p2pkh(hash: Hash160) -> Self {
        Address::P2pkh(hash)
    }

    /// Build a P2SH address from a 160-bit script hash.
    pub fn p2sh(hash: Hash160) -> Self {
        Address::P2sh(hash)
    }

    /// Encode to the network's string form (base58Check or bech32).
    /// Frozen shape; P1-B2 implements.
    pub fn display(&self, params: &Params) -> String {
        // Core key_io.cpp `DestinationEncoder`: prefix ‖ 20-byte hash,
        // base58Check. The Bech32 arm is dormant on RTM (ADR-0004) but
        // renders per BIP-173 v0 with the stored HRP.
        match self {
            Address::P2pkh(hash) => {
                let mut payload = vec![params.address.p2pkh];
                payload.extend_from_slice(hash.as_bytes());
                b58check_encode(&payload)
            }
            Address::P2sh(hash) => {
                let mut payload = vec![params.address.p2sh];
                payload.extend_from_slice(hash.as_bytes());
                b58check_encode(&payload)
            }
            Address::Bech32 { hrp, program } => bech32_encode_witness(hrp, 0, program),
        }
    }

    /// Parse a network address string (rejects wrong prefixes for `params`).
    /// Frozen shape; P1-B2 implements.
    pub fn parse(s: &str, params: &Params) -> Result<Self, DecodeError> {
        if s.is_empty() {
            return Err(DecodeError::Invalid("empty address".into()));
        }
        // Bound the input BEFORE any decode (Fable 004): b58_decode is
        // quadratic in the length and parse runs on the UI thread, so a
        // multi-megabyte paste would freeze the window. No valid base58Check
        // or bech32 address exceeds 90 characters (a 21-byte base58Check
        // payload is 25 chars; the longest bech32 form is well under 80).
        let chars = s.chars().count();
        if chars > 90 {
            return Err(DecodeError::Invalid(format!(
                "address is {chars} characters; the maximum is 90"
            )));
        }
        // Core key_io.cpp `DecodeDestination`: base58Check first (P2PKH /
        // P2SH). A string with a valid base58Check checksum settles there —
        // right or wrong — and is never re-read as bech32.
        if let Ok(payload) = b58check_decode(s) {
            // Length BEFORE indexing (Fable 004): base58Check accepts any
            // 4+-byte string with a valid checksum — e.g. "3QJmnh" decodes
            // to the EMPTY payload — so the prefix must never be read from
            // an unchecked slice.
            if payload.len() != 21 {
                return Err(DecodeError::Invalid(format!(
                    "base58Check payload after the prefix is {} bytes; expected 20 (a Hash160)",
                    payload.len().saturating_sub(1)
                )));
            }
            let prefix = payload[0];
            if prefix != params.address.p2pkh && prefix != params.address.p2sh {
                return Err(DecodeError::Invalid(format!(
                    "base58Check prefix 0x{prefix:02x} is not a {} P2PKH (0x{:02x}) or P2SH (0x{:02x}) address",
                    params.chain, params.address.p2pkh, params.address.p2sh
                )));
            }
            let hash_bytes: [u8; 20] = match payload[1..].try_into() {
                Ok(b) => b,
                Err(_) => return Err(DecodeError::Invalid("hash is not exactly 20 bytes".into())),
            };
            let hash = Hash160::from_stored(hash_bytes);
            return if prefix == params.address.p2pkh {
                Ok(Address::P2pkh(hash))
            } else {
                Ok(Address::P2sh(hash))
            };
        }
        // Otherwise bech32 (dormant on RTM — ADR-0004): the HRP must match
        // the chain's frozen HRP case-insensitively; the frozen variant is
        // BIP-173 v0 with programs capped at 39 bytes.
        let (hrp, words) = bech32_decode(s)?;
        if !hrp.eq_ignore_ascii_case(params.address.bech32) {
            return Err(DecodeError::Invalid(format!(
                "bech32 HRP {hrp:?} != {} HRP {:?}",
                params.chain, params.address.bech32
            )));
        }
        let (_hrp, version, program) = bech32_decode_witness(&(hrp, words))?;
        if version != 0 {
            return Err(DecodeError::Invalid(format!(
                "witness version {version}; the frozen variant is BIP-173 v0"
            )));
        }
        if program.len() > 39 {
            return Err(DecodeError::Invalid(format!(
                "witness program is {} bytes; the frozen variant caps at 39",
                program.len()
            )));
        }
        Ok(Address::Bech32 {
            hrp: params.address.bech32.to_string(),
            program,
        })
    }
}

/// Encode a private key to WIF for `params` (`compressed` appends the 0x01
/// flag byte). Frozen shape; P1-B2 implements.
pub fn wif_encode(key: &[u8], compressed: bool, params: &Params) -> String {
    // Core key_io.cpp `EncodeSecret`: SECRET_KEY prefix ‖ 32-byte key ‖
    // (0x01 if compressed), base58Check. The frozen signature cannot express
    // failure for a wrong key length, so the 32-byte contract is a debug
    // assert (a caller programming error, not input data).
    debug_assert_eq!(key.len(), 32, "WIF keys are 32 bytes");
    let mut payload = vec![params.address.wif];
    payload.extend_from_slice(key);
    if compressed {
        payload.push(0x01);
    }
    b58check_encode(&payload)
}

/// Parse a WIF private key for `params`; returns the raw key bytes and the
/// compression flag. Rejects wrong prefix, bad checksum, and any input
/// longer than a WIF can be (over 52 characters).
/// Frozen shape; P1-B2 implements.
pub fn wif_parse(s: &str, params: &Params) -> Result<(Vec<u8>, bool), DecodeError> {
    // Bound the input BEFORE any decode (Fable 004): b58_decode is
    // quadratic in the length, so a huge paste would cost a quadratic
    // base58 decode. A WIF is base58Check of a 33-byte (uncompressed) or
    // 34-byte (compressed) payload — 37/38 bytes with the 4-byte checksum —
    // whose base58 encoding never exceeds 52 characters: a k-leading-zero
    // byte 38-byte value encodes to at most floor((8·(38−k))/log₂58) + 1 +
    // k digits, which peaks at 52 for k ∈ {0,1,2} (and the 37-byte form is
    // shorter still). Anything longer can never be a WIF, so refuse before
    // the decode with the same error kind a malformed WIF gets.
    let chars = s.chars().count();
    if chars > 52 {
        return Err(DecodeError::Invalid(format!(
            "WIF is {chars} characters; the maximum is 52"
        )));
    }
    // Core key_io.cpp `DecodeSecret`: prefix ‖ 32-byte key ‖ (0x01 if
    // compressed) — a 33-byte payload is uncompressed, a 34-byte payload
    // must end in 0x01, and the prefix must equal the chain's WIF prefix.
    let payload = b58check_decode(s)?;
    let (compressed, key_end) = if payload.len() == 33 {
        (false, 33)
    } else if payload.len() == 34 && payload[33] == 0x01 {
        (true, 33)
    } else {
        return Err(DecodeError::Invalid(format!(
            "WIF payload is {} bytes; expected 33 (uncompressed) or 34 ending in 0x01 (compressed)",
            payload.len()
        )));
    };
    if payload[0] != params.address.wif {
        return Err(DecodeError::Invalid(format!(
            "WIF prefix 0x{:02x} != {} WIF prefix 0x{:02x}",
            payload[0], params.chain, params.address.wif
        )));
    }
    Ok((payload[1..key_end].to_vec(), compressed))
}

/// A `raptoreum:` payment URI (BIP-21-style query; spec 13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentUri {
    /// The destination address string.
    pub address: String,
    /// Optional `amount` query value (in RTM, not satoshi).
    pub amount: Option<String>,
    /// Optional `label` query value.
    pub label: Option<String>,
    /// Optional `message` query value.
    pub message: Option<String>,
}

impl PaymentUri {
    /// Render the URI (`raptoreum:<address>?amount=…&label=…&message=…`).
    /// Frozen shape; P1-B2 implements.
    pub fn render(&self) -> String {
        // The address renders verbatim (Core never percent-encodes an
        // address in a URI; the recorded vectors keep it raw). Query keys
        // render in fixed order: amount → label → message.
        let mut s = format!("raptoreum:{}", self.address);
        if let Some(a) = &self.amount {
            // A decoded amount can hold any character, so percent-encode it
            // exactly like label and message; otherwise the rendered URI
            // would not re-parse to the same struct (the uri fuzz invariant).
            let a = percent_encode(a);
            s.push_str(&format!("?amount={a}"));
        }
        if let Some(l) = &self.label {
            let l = percent_encode(l);
            s.push_str(if self.amount.is_some() { "&" } else { "?" });
            s.push_str(&format!("label={l}"));
        }
        if let Some(m) = &self.message {
            let m = percent_encode(m);
            s.push_str(if self.amount.is_some() || self.label.is_some() {
                "&"
            } else {
                "?"
            });
            s.push_str(&format!("message={m}"));
        }
        s
    }

    /// Parse a `raptoreum:` URI. Frozen shape; P1-B2 implements. The same
    /// reading as [`PaymentUri::parse_link`], with the refusal as a
    /// [`DecodeError`].
    pub fn parse(s: &str) -> Result<Self, DecodeError> {
        Self::parse_link(s).map_err(DecodeError::from)
    }

    /// Parse a `raptoreum:` payment link: the one parser the app ships
    /// (the GUI's Send form reads links through it) and the one the `uri`
    /// fuzz target runs (P6-V30, finding 055 item 2). It reads the link's
    /// structure only; a caller adds its own rules on top (the GUI: the
    /// address is valid for the network, the amount is an RTM amount above
    /// zero).
    ///
    /// Shape: `raptoreum:<address>[?<key>=<value>&…]`. The answers to the
    /// cases where the GUI's old copy and this parser disagreed:
    /// - **Scheme case:** ignored (RFC 3986; upper-case QR codes are
    ///   common, and Core's `QUrl` compares the same way). The address
    ///   keeps its case (base58 is case-sensitive); [`render`] writes
    ///   `raptoreum:` in lower case.
    /// - **Unknown parameters:** ignored, as are bare flags without `=`
    ///   (a payer's wallet may add fields we don't know). A required one —
    ///   any key starting `req-` (BIP-21), with or without a value —
    ///   refuses the link: the payer set a condition we don't understand.
    /// - **`message`:** read into [`PaymentUri::message`], like `label`.
    ///   The GUI doesn't show it.
    /// - **Repeats:** a second `amount` refuses the link, even if either is
    ///   blank (wallets differ on which one they take, and it is money). A
    ///   repeated `label` or `message`: the last one wins (as Core's Qt
    ///   wallet does).
    /// - **Trailing `?`, empty pairs** (`?`, `&&`, a trailing `&`): skipped.
    ///   `raptoreum:<address>?` is a link with no parameters.
    /// - **Bad percent escapes:** a `%` not followed by two hex digits stays
    ///   as typed (`100%`); decoded bytes that are not UTF-8 become U+FFFD.
    ///   Values are percent-decoded; keys and the address are not.
    /// - **Whitespace:** kept. Every field is its decoded text, verbatim,
    ///   so [`render`] → parse round-trips; the caller trims what it shows
    ///   or uses (the GUI trims the address, amount and label, and treats a
    ///   blank value as absent).
    ///
    /// Refused: no `raptoreum:` scheme, an empty address, a `req-`
    /// parameter, a repeated `amount`.
    ///
    /// [`render`]: PaymentUri::render
    pub fn parse_link(s: &str) -> Result<Self, PaymentUriError> {
        const SCHEME: &str = "raptoreum:";
        let Some(prefix) = s.get(..SCHEME.len()) else {
            return Err(PaymentUriError::NotALink);
        };
        if !prefix.eq_ignore_ascii_case(SCHEME) {
            return Err(PaymentUriError::NotALink);
        }
        let s = &s[SCHEME.len()..];
        let (addr_part, query) = s.split_once('?').unwrap_or((s, ""));
        if addr_part.is_empty() {
            return Err(PaymentUriError::NoAddress);
        }
        let mut out = PaymentUri {
            address: addr_part.to_string(),
            amount: None,
            label: None,
            message: None,
        };
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = match pair.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (pair, None),
            };
            if key.starts_with("req-") {
                return Err(PaymentUriError::UnknownRequirement(key.to_owned()));
            }
            let Some(value) = value else {
                continue; // a bare flag
            };
            let field = match key {
                "amount" if out.amount.is_some() => {
                    return Err(PaymentUriError::AmountRepeated);
                }
                "amount" => &mut out.amount,
                "label" => &mut out.label,
                "message" => &mut out.message,
                _ => continue, // an unknown optional parameter
            };
            *field = Some(percent_decode(value));
        }
        Ok(out)
    }
}

/// Why [`PaymentUri::parse_link`] refused a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaymentUriError {
    /// The text does not start with `raptoreum:` (any case).
    NotALink,
    /// Nothing between the scheme and the `?`.
    NoAddress,
    /// A `req-` parameter (BIP-21): a condition of the payment this wallet
    /// does not know. Holds the key.
    UnknownRequirement(String),
    /// `amount` appears more than once.
    AmountRepeated,
}

impl fmt::Display for PaymentUriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PaymentUriError::NotALink => f.write_str("not a raptoreum: URI"),
            PaymentUriError::NoAddress => f.write_str("no address after the raptoreum: scheme"),
            PaymentUriError::UnknownRequirement(k) => {
                write!(f, "unknown required parameter {k:?}")
            }
            PaymentUriError::AmountRepeated => f.write_str("duplicate amount parameter"),
        }
    }
}

impl From<PaymentUriError> for DecodeError {
    fn from(e: PaymentUriError) -> Self {
        DecodeError::Invalid(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Private codecs — hand-rolled: rl-primitives has no dependencies (the
// bitcoin crate is off-limits, AGENTS rule 6). Mirrors Core
// src/base58.{h,cpp} (base58Check) and BIP-173 (bech32).
// ---------------------------------------------------------------------------

const B58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Base58 of `data` (Core `EncodeBase58`): big-integer division plus one
/// leading `1` per leading zero byte.
fn b58_encode(data: &[u8]) -> String {
    let mut digits: Vec<u8> = Vec::new(); // little-endian base-58 limbs
    for &byte in data {
        let mut carry = byte as u32;
        for limb in &mut digits {
            let v = *limb as u32 * 256 + carry;
            *limb = (v % 58) as u8;
            carry = v / 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::new();
    for &b in data {
        if b != 0 {
            break;
        }
        out.push('1');
    }
    for limb in digits.iter().rev().skip_while(|&&d| d == 0) {
        out.push(B58_ALPHABET[*limb as usize] as char);
    }
    out
}

/// Inverse of [`b58_encode`]; `Err` on a character outside the alphabet.
fn b58_decode(s: &str) -> Result<Vec<u8>, DecodeError> {
    let bytes = s.as_bytes();
    let leading_ones = bytes.iter().take_while(|&&c| c == b'1').count();
    let mut limbs: Vec<u8> = Vec::new(); // little-endian base-256 limbs
    for &c in bytes {
        let value = B58_ALPHABET
            .iter()
            .position(|&a| a == c)
            .ok_or_else(|| DecodeError::Invalid(format!("not base58: {}", c as char)))?;
        let mut carry = value as u32;
        for limb in &mut limbs {
            let v = *limb as u32 * 58 + carry;
            *limb = (v % 256) as u8;
            carry = v / 256;
        }
        while carry > 0 {
            limbs.push((carry % 256) as u8);
            carry /= 256;
        }
    }
    while limbs.last() == Some(&0) {
        limbs.pop();
    }
    limbs.reverse();
    Ok(std::iter::repeat_n(0u8, leading_ones)
        .chain(limbs)
        .collect())
}

/// base58Check: payload ‖ double-SHA256 checksum (first 4 bytes).
fn b58check_encode(payload: &[u8]) -> String {
    let checksum = crate::hash::sha256d(payload);
    let mut buf = payload.to_vec();
    buf.extend_from_slice(&checksum[..4]);
    b58_encode(&buf)
}

/// Inverse of [`b58check_encode`]; `Err` on a bad character or checksum.
fn b58check_decode(s: &str) -> Result<Vec<u8>, DecodeError> {
    let full = b58_decode(s)?;
    if full.len() < 4 {
        return Err(DecodeError::Invalid(format!(
            "base58Check payload is {} bytes; expected at least 4",
            full.len()
        )));
    }
    let (payload, checksum) = full.split_at(full.len() - 4);
    let sum = crate::hash::sha256d(payload);
    if &sum[..4] != checksum {
        return Err(DecodeError::Invalid("base58Check checksum mismatch".into()));
    }
    Ok(payload.to_vec())
}

const B32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const B32_GEN: [u32; 7] = [
    0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3, 0x1739c7c9, 0x1901584c,
];

fn bech32_polymod(values: &[u8]) -> u32 {
    let mut chk: u32 = 1;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x1ffffff) << 5) ^ v as u32;
        for (i, poly) in B32_GEN.iter().enumerate() {
            chk ^= if (top >> i) & 1 == 1 { *poly } else { 0 };
        }
    }
    chk
}

fn bech32_hrp_expand(hrp: &str) -> Vec<u8> {
    let mut out: Vec<u8> = hrp.bytes().map(|b| b >> 5).collect();
    out.push(0);
    out.extend(hrp.bytes().map(|b| b & 0x1f));
    out
}

fn bech32_checksum(hrp: &str, data: &[u8]) -> Vec<u8> {
    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(data);
    values.extend_from_slice(&[0; 6]);
    let polymod = bech32_polymod(&values) ^ 1;
    (0..6)
        .map(|i| ((polymod >> (5 * (5 - i))) & 0x1f) as u8)
        .collect()
}

fn bech32_encode(hrp: &str, data: &[u8], upper: bool) -> String {
    // BIP-173: the checksum always runs over the lowercase HRP; an
    // uppercase output is a pure case flip of the lowercase string.
    let lhrp = hrp.to_ascii_lowercase();
    let checksum = bech32_checksum(&lhrp, data);
    let mut out = String::with_capacity(hrp.len() + 1 + data.len() + 6);
    out.push_str(hrp);
    out.push('1');
    for &d in data.iter().chain(checksum.iter()) {
        out.push(B32_CHARSET[d as usize] as char);
    }
    if upper {
        out = out.to_ascii_uppercase();
    }
    out
}

/// BIP-173 witness encoding: `hrp + '1' + version + convertbits(program,
/// 8 → 5, pad=true)`. Case follows the HRP (all-uppercase → uppercase
/// output; mixed-case HRPs are never produced here).
fn bech32_encode_witness(hrp: &str, ver: u8, prog: &[u8]) -> String {
    let mut data: Vec<u8> = vec![ver & 0x1f];
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in prog {
        acc = (acc << 8) | byte as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            data.push(((acc >> bits) & 0x1f) as u8);
        }
    }
    if bits > 0 {
        data.push(((acc << (5 - bits)) & 0x1f) as u8);
    }
    let upper = !hrp.is_empty() && hrp.bytes().all(|b| b.is_ascii_uppercase());
    bech32_encode(hrp, &data, upper)
}

/// BIP-173 decoder: returns the lowercase HRP and the data words
/// (version + program groups, checksum excluded).
///
/// Rejects mixed case, a missing separator, non-alphabetic HRPs,
/// off-charset characters and a bad checksum.
fn bech32_decode(s: &str) -> Result<(String, Vec<u8>), DecodeError> {
    if s.is_empty() || s.len() > 90 {
        return Err(DecodeError::Invalid(format!(
            "bech32 string is {} chars; must fit the 90-char limit",
            s.len()
        )));
    }
    let lower = s.to_ascii_lowercase();
    let upper = s.to_ascii_uppercase();
    if s != lower.as_str() && s != upper.as_str() {
        return Err(DecodeError::Invalid(
            "bech32 string mixes uppercase and lowercase".into(),
        ));
    }
    let s = lower.as_str();
    let sep = s
        .rfind('1')
        .ok_or_else(|| DecodeError::Invalid("bech32 string has no '1' separator".into()))?;
    let hrp = &s[..sep];
    if hrp.is_empty() || !hrp.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(DecodeError::Invalid("invalid bech32 HRP".into()));
    }
    let rest = &s[sep + 1..];
    if rest.len() < 6 {
        return Err(DecodeError::Invalid(
            "bech32 data part shorter than the 6-char checksum".into(),
        ));
    }
    let data: Result<Vec<u8>, DecodeError> = rest
        .bytes()
        .map(|b| {
            B32_CHARSET
                .iter()
                .position(|&c| c == b)
                .map(|p| p as u8)
                .ok_or_else(|| {
                    DecodeError::Invalid(format!("char {} not in bech32 charset", b as char))
                })
        })
        .collect();
    let data = data?;
    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(&data);
    if bech32_polymod(&values) != 1 {
        return Err(DecodeError::Invalid("bad bech32 checksum".into()));
    }
    Ok((hrp.to_string(), data[..data.len() - 6].to_vec()))
}

/// Witness decode over [`bech32_decode`] output: `(hrp, words)` →
/// `(hrp, version, program)`. Regroups the 5-bit program words into bytes
/// (pad=false); a non-zero partial group — or an empty program — is an
/// error (BIP-173 `IsValidWitnessProgram`).
fn bech32_decode_witness(data: &(String, Vec<u8>)) -> Result<(String, u8, Vec<u8>), DecodeError> {
    let (hrp, words) = data;
    if words.is_empty() {
        return Err(DecodeError::Invalid("empty witness data".into()));
    }
    let version = words[0];
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut program: Vec<u8> = Vec::new();
    for &w in &words[1..] {
        acc = (acc << 5) | w as u32;
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            program.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if bits >= 5 || ((acc << (8 - bits)) & 0xff) != 0 {
        return Err(DecodeError::Invalid(
            "non-zero trailing bits in witness program".into(),
        ));
    }
    if program.is_empty() {
        return Err(DecodeError::Invalid("empty witness program".into()));
    }
    Ok((hrp.clone(), version, program))
}

/// RFC 3986 percent-encoding for BIP-21-style URI fields: unreserved bytes
/// pass through, everything else becomes `%XX` (uppercase hex).
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Inverse of [`percent_encode`]. `+` stays `+` (BIP-21 is not form
/// encoding). A `%` that does not start a hex pair stays as typed, and
/// decoded bytes that are not UTF-8 become U+FFFD ([`PaymentUri::parse_link`]:
/// a link is read, never refused, for its label's spelling).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex_val),
                bytes.get(i + 2).copied().and_then(hex_val),
            )
        {
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    // Vector tests panic on mismatch (clippy.toml allow-unwrap-in-tests intent).
    #![allow(clippy::expect_used)]
    use super::*;
    use std::path::Path;

    fn hex(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0, "odd-length hex: {s}");
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Collect every `"key": "value"` string field from a machine-written
    /// vector file. Zero-dependency by design (rl-primitives has no JSON
    /// crate) — same pattern as the P1-B1 tx vector-corpus tests.
    fn json_string_fields(text: &str, key: &str) -> Vec<String> {
        let pat = format!("\"{key}\": \"");
        let mut out = Vec::new();
        let mut idx = 0;
        while let Some(rel) = text[idx..].find(&pat) {
            let start = idx + rel + pat.len();
            let end = text[start..].find('"').expect("unterminated string value");
            out.push(text[start..start + end].to_string());
            idx = start;
        }
        out
    }

    /// Collect every `"key": <scalar>` field — string contents, or the raw
    /// literal token (`null`/`true`/…) up to the next `,` or newline.
    fn json_scalar_fields(text: &str, key: &str) -> Vec<String> {
        let pat = format!("\"{key}\": ");
        let mut out = Vec::new();
        let mut idx = 0;
        while let Some(rel) = text[idx..].find(&pat) {
            let start = idx + rel + pat.len();
            let rest = &text[start..];
            let v = if let Some(stripped) = rest.strip_prefix('"') {
                let end = stripped.find('"').expect("unterminated string value");
                stripped[..end].to_string()
            } else {
                let end = rest
                    .find(|c| [',', '\n', '}', ']'].contains(&c))
                    .expect("unterminated scalar");
                rest[..end].trim().to_string()
            };
            out.push(v);
            idx = start;
        }
        out
    }

    fn opt(t: String) -> Option<String> {
        if t == "null" { None } else { Some(t) }
    }

    fn read_vector(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../test-vectors/addresses/{name}"));
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    fn with_bech32_hrp(base: &Params, hrp: &'static str) -> Params {
        let mut p = *base;
        p.address.bech32 = hrp;
        p
    }

    #[test]
    fn address_constructors_hold_hashes() {
        let h = Hash160::ZERO;
        assert_eq!(Address::p2pkh(h), Address::P2pkh(h));
        assert_eq!(Address::p2sh(h), Address::P2sh(h));
        assert_eq!(
            Address::Bech32 {
                hrp: "rtm".into(),
                program: vec![0, 1]
            },
            Address::Bech32 {
                hrp: "rtm".into(),
                program: vec![0, 1]
            }
        );
    }

    #[test]
    fn uri_shape_carries_bip21_fields() {
        let u = PaymentUri {
            address: "R…".into(),
            amount: Some("0.5".into()),
            label: None,
            message: Some("coffee".into()),
        };
        assert_eq!(u.amount.as_deref(), Some("0.5"));
        assert_eq!(u.message.as_deref(), Some("coffee"));
    }

    /// Every node-recorded vector for one chain round-trips: base58
    /// `display`↔`parse` byte-identical, WIF encode↔parse byte-identical,
    /// and the recorded bech32-attempt evidence matches ADR-0004.
    fn check_chain(file: &str, params: &Params) {
        let text = read_vector(file);

        // node-recorded addresses (dedupe adjacent repeats: each address
        // appears in its entry plus the getaddressinfo/validateaddress
        // payloads) — order: P2PKH first, then P2SH.
        let mut addrs = json_string_fields(&text, "address");
        addrs.dedup();
        assert_eq!(addrs.len(), 2, "one P2PKH + one P2SH address expected");

        let wifs = json_string_fields(&text, "wif");
        assert_eq!(wifs.len(), 1);

        let mut spks = json_string_fields(&text, "scriptPubKey");
        spks.dedup();
        assert_eq!(spks.len(), 2);
        let pk_spk = spks
            .iter()
            .find(|s| s.starts_with("76a914"))
            .cloned()
            .expect("P2PKH scriptPubKey in corpus");
        let sh_spk = spks
            .iter()
            .find(|s| s.starts_with("a914"))
            .cloned()
            .expect("P2SH scriptPubKey in corpus");

        // --- P2PKH: parse → P2pkh(hash from the node's own scriptPubKey)
        let p2pkh_addr = &addrs[0];
        let parsed = Address::parse(p2pkh_addr, params).expect("parse P2PKH address");
        let bytes = hex(&pk_spk);
        assert_eq!(bytes.len(), 25);
        let hash = Hash160::from_stored(bytes[3..23].try_into().unwrap());
        assert_eq!(parsed, Address::P2pkh(hash));
        assert_eq!(parsed.display(params), *p2pkh_addr);

        // --- P2SH: same round-trip
        let p2sh_addr = &addrs[1];
        let parsed = Address::parse(p2sh_addr, params).expect("parse P2SH address");
        let bytes = hex(&sh_spk);
        assert_eq!(bytes.len(), 23);
        let hash = Hash160::from_stored(bytes[2..22].try_into().unwrap());
        assert_eq!(parsed, Address::P2sh(hash));
        assert_eq!(parsed.display(params), *p2sh_addr);

        // --- WIF: parse → 32-byte key + compressed flag; encode byte-identical
        let (key, compressed) = wif_parse(&wifs[0], params).expect("wif parse");
        assert!(compressed);
        assert_eq!(key.len(), 32);
        assert_ne!(&key, &vec![0u8; 32]);
        assert_eq!(wif_encode(&key, compressed, params), wifs[0]);

        // --- bech32 attempt: the node rejected a type argument — the
        //     recorded evidence for ADR-004 (no SegWit, no HRP): `ok` is
        //     false and the RPC error is getnewaddress's usage text
        //     (label-only signature, no address_type parameter). The hand
        //     scanner stops at the first escaped quote inside the embedded
        //     double-encoded JSON payload, so the captured `error` fragment
        //     is truncated mid-payload: pin its prefix, and pin the full
        //     usage signature directly against the raw capture.
        assert_eq!(json_scalar_fields(&text, "ok"), vec!["false".to_string()]);
        let err = &json_string_fields(&text, "error")[0];
        assert!(
            err.starts_with("getnewaddress: HTTP 500:"),
            "bech32 attempt: {err}"
        );
        assert!(
            text.contains(r#"getnewaddress ( \\\"label\\\" )"#),
            "recorded usage text must name the label-only getnewaddress signature"
        );
    }

    #[test]
    fn mainnet_vectors() {
        check_chain("mainnet.json", &Params::MAINNET);
    }

    #[test]
    fn regtest_vectors() {
        check_chain("regtest.json", &Params::REGTEST);
    }

    #[test]
    fn cross_chain_and_bad_checksum_rejected() {
        let main = read_vector("mainnet.json");
        let reg = read_vector("regtest.json");
        let main_addr = &json_string_fields(&main, "address")[0];
        let reg_addr = &json_string_fields(&reg, "address")[0];
        let main_wif = &json_string_fields(&main, "wif")[0];
        let reg_wif = &json_string_fields(&reg, "wif")[0];

        // valid strings from the other chain reject (prefix mismatch)
        assert!(Address::parse(main_addr, &Params::REGTEST).is_err());
        assert!(Address::parse(reg_addr, &Params::MAINNET).is_err());
        assert!(wif_parse(main_wif, &Params::REGTEST).is_err());
        assert!(wif_parse(reg_wif, &Params::MAINNET).is_err());

        // corrupted checksum rejects
        let mut bad = main_addr.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == 'k' { 'h' } else { 'k' });
        assert!(Address::parse(&bad, &Params::MAINNET).is_err());
        let mut bad = main_wif.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == 'k' { 'h' } else { 'k' });
        assert!(wif_parse(&bad, &Params::MAINNET).is_err());

        // a WIF is not an address (34-byte payload, not 21)
        assert!(Address::parse(main_wif, &Params::MAINNET).is_err());
        // garbage rejects
        assert!(Address::parse("not an address", &Params::MAINNET).is_err());
        assert!(Address::parse("", &Params::MAINNET).is_err());
    }

    #[test]
    fn wif_uncompressed_roundtrip() {
        let key = [0x2Au8; 32];
        let s = wif_encode(&key, false, &Params::MAINNET);
        let (got, compressed) = wif_parse(&s, &Params::MAINNET).expect("uncompressed wif");
        assert_eq!(got, key.to_vec());
        assert!(!compressed);
        // compressed form of the same key differs and round-trips too
        let sc = wif_encode(&key, true, &Params::MAINNET);
        assert_ne!(s, sc);
        let (got, compressed) = wif_parse(&sc, &Params::MAINNET).expect("compressed wif");
        assert_eq!(got, key.to_vec());
        assert!(compressed);
    }

    #[test]
    fn bech32_bip173_spec_vectors() {
        // BIP-173 spec example (upstream BIP text — RTM Core defines no HRP,
        // so the spec's own vectors double as the codec oracle; ADR-0004).
        // The spec's mainnet P2WPKH example decodes to this program (its
        // example pubkey is the secp256k1 G point, which hashes to
        // e6c7fcea… instead — the pairing that matters is the address).
        const PROG: &str = "751e76e8199196d454941c45d1b3a323f1433bd6";
        let program = hex(PROG).to_vec();
        assert_eq!(program.len(), 20);

        // encode → the BIP-173 example string (both cases)
        assert_eq!(
            bech32_encode_witness("bc", 0, &program),
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"
        );
        assert_eq!(
            bech32_encode_witness("BC", 0, &program),
            "BC1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KV8F3T4"
        );
        // decode → hrp + witness version 0 + program
        let (hrp, ver, prog) = bech32_decode_witness(
            &bech32_decode("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4").unwrap(),
        )
        .unwrap();
        assert_eq!(hrp, "bc");
        assert_eq!(ver, 0);
        assert_eq!(prog, program);

        // mixed case is invalid (BIP-173)
        assert!(bech32_decode("bc1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KV8F3T4").is_err());
        // corrupt checksum is invalid
        assert!(bech32_decode("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t5").is_err());
    }

    #[test]
    fn bech32_dormant_hrp_roundtrip() {
        // The frozen AddressPrefix HRP values (ADR-0004: dormant, not
        // Core-defined) are self-consistent: encode → parse → encode
        // round-trips under both chains.
        let program = vec![0u8; 20];
        for params in [Params::MAINNET, Params::REGTEST] {
            let addr = Address::Bech32 {
                hrp: params.address.bech32.to_string(),
                program: program.clone(),
            };
            let s = addr.display(&params);
            let parsed = Address::parse(&s, &params).expect("parse bech32");
            assert_eq!(parsed, addr);
            assert_eq!(parsed.display(&params), s);
        }
    }

    #[test]
    fn bech32_parse_bounds_and_rejections() {
        let p_bc = with_bech32_hrp(&Params::MAINNET, "bc");
        // Program of the BIP-173 mainnet example address (see
        // bech32_bip173_spec_vectors): display must reproduce the spec string.
        let program = hex("751e76e8199196d454941c45d1b3a323f1433bd6").to_vec();
        // valid v0 decodes through the public API (HRP match, case-insensitive)
        let s = bech32_encode_witness("bc", 0, &program);
        let parsed = Address::parse(&s, &p_bc).expect("parse bc");
        assert_eq!(
            parsed,
            Address::Bech32 {
                hrp: "bc".into(),
                program: program.clone()
            }
        );
        assert_eq!(
            parsed.display(&p_bc),
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"
        );
        // HRP mismatch rejects
        assert!(Address::parse(&s, &Params::MAINNET).is_err()); // wants "rtm"
        // witness version != 0 rejects (the frozen variant is BIP-173 v0)
        let s5 = bech32_encode_witness("bc", 5, &program);
        assert!(Address::parse(&s5, &p_bc).is_err());
        // program longer than BIP-173's 39-byte max (40 incl. version) rejects
        let long = vec![0u8; 40];
        let slong = bech32_encode_witness("bc", 0, &long);
        assert!(Address::parse(&slong, &p_bc).is_err());
        // 39-byte program is the maximum that parses
        let max = vec![0u8; 39];
        let smax = bech32_encode_witness("bc", 0, &max);
        assert!(Address::parse(&smax, &p_bc).is_ok());
    }

    #[test]
    fn uri_roundtrip_corpus() {
        let text = read_vector("uri.json");
        let uris = json_string_fields(&text, "uri");
        assert_eq!(uris.len(), 5, "uri corpus pair count");
        let addresses = json_string_fields(&text, "address");
        let amounts = json_scalar_fields(&text, "amount");
        let labels = json_scalar_fields(&text, "label");
        let messages = json_scalar_fields(&text, "message");
        assert_eq!(uris.len(), addresses.len());
        assert_eq!(uris.len(), amounts.len());
        assert_eq!(uris.len(), labels.len());
        assert_eq!(uris.len(), messages.len());

        for (i, uri) in uris.iter().enumerate() {
            let p = PaymentUri::parse(uri).unwrap_or_else(|e| panic!("{uri}: {e}"));
            assert_eq!(p.address, addresses[i], "pair {i} address");
            assert_eq!(p.amount, opt(amounts[i].clone()), "pair {i} amount");
            assert_eq!(p.label, opt(labels[i].clone()), "pair {i} label");
            assert_eq!(p.message, opt(messages[i].clone()), "pair {i} message");
            // render is byte-identical to the recorded URI
            assert_eq!(p.render(), *uri, "render mismatch for pair {i}");
            // and the round-trip composes
            assert_eq!(PaymentUri::parse(&p.render()).unwrap(), p);
        }
    }

    #[test]
    fn uri_render_fixed_key_order() {
        // keys always render amount → label → message, regardless of how
        // the struct was filled
        let u = PaymentUri {
            address: "R…".into(),
            amount: Some("1".into()),
            label: Some("L".into()),
            message: Some("M".into()),
        };
        assert_eq!(u.render(), "raptoreum:R…?amount=1&label=L&message=M");
        let only = PaymentUri {
            address: "yayf91gNDFjuzSaq7uqWBYSRCTcEw6z1Us".into(),
            amount: None,
            label: None,
            message: Some("hi".into()),
        };
        assert_eq!(
            only.render(),
            "raptoreum:yayf91gNDFjuzSaq7uqWBYSRCTcEw6z1Us?message=hi"
        );
    }

    #[test]
    fn uri_amount_percent_encoded_round_trip() {
        // A decoded amount can hold any character (parse percent-decodes
        // every value); render must percent-encode it so the rendered URI
        // always re-parses to the identical struct (the uri fuzz target's
        // invariant). Pre-fix this crashed: amount "1&" rendered raw as
        // `…?amount=1&` and the re-parse failed on the empty pair.
        let p = PaymentUri::parse("raptoreum:RTYTest?amount=1%26")
            .unwrap_or_else(|e| panic!("raptoreum:RTYTest?amount=1%26: {e}"));
        assert_eq!(p.address, "RTYTest");
        assert_eq!(p.amount.as_deref(), Some("1&"));
        assert_eq!(p.render(), "raptoreum:RTYTest?amount=1%26");
        assert_eq!(PaymentUri::parse(&p.render()).unwrap(), p);

        // Normal amounts render byte-for-byte unchanged (percent_encode
        // keeps digits and '.'): no recorded vector moves.
        let addr = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";
        for a in ["0.5", "12"] {
            let u = PaymentUri::parse(&format!("raptoreum:{addr}?amount={a}"))
                .unwrap_or_else(|e| panic!("amount={a}: {e}"));
            assert_eq!(u.amount.as_deref(), Some(a));
            assert_eq!(u.render(), format!("raptoreum:{addr}?amount={a}"));
        }
    }

    #[test]
    fn uri_rejections() {
        // wrong scheme
        assert!(PaymentUri::parse("bitcoin:R…").is_err());
        // empty address
        assert!(PaymentUri::parse("raptoreum:").is_err());
        // duplicate amount
        assert!(PaymentUri::parse("raptoreum:R…?amount=1&amount=2").is_err());
        // P6-V30: an unknown key, a bad percent escape, a trailing empty
        // pair, a key without '=' and a trailing '?' are no longer refused
        // (the GUI's answers; see the link_* tests below). A required
        // parameter is.
        assert!(PaymentUri::parse("raptoreum:R…?req-foo=1").is_err());
        // a wrong scheme in ANY case is still rejected
        assert!(PaymentUri::parse("BITCOIN:RM8D…UFh").is_err());
        assert!(PaymentUri::parse("Bitcoin:RM8D…UFh").is_err());
    }

    #[test]
    fn uri_scheme_matches_case_insensitively() {
        // Uppercase QR codes are common: the scheme matches
        // case-insensitively (RFC 3986; Core's QUrl compares the same way),
        // while the address keeps its original case (base58 is
        // case-sensitive).
        const ADDR: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";
        for prefix in ["RAPTOREUM:", "Raptoreum:", "raptoreum:"] {
            let p = PaymentUri::parse(&format!("{prefix}{ADDR}?amount=1.5"))
                .unwrap_or_else(|e| panic!("{prefix}{ADDR}: {e}"));
            assert_eq!(p.address, ADDR, "{prefix}");
            assert_eq!(p.amount.as_deref(), Some("1.5"), "{prefix}");
            // the render stays canonical lowercase
            assert_eq!(p.render(), format!("raptoreum:{ADDR}?amount=1.5"));
        }
    }

    // P6-V30 (finding 055 item 2): the one link parser's answers, one test
    // per difference the GUI copy and this one had (see `PaymentUri::parse`).

    const LINK_ADDR: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";

    fn link(query: &str) -> Result<PaymentUri, DecodeError> {
        PaymentUri::parse(&format!("raptoreum:{LINK_ADDR}{query}"))
    }

    fn fields(query: &str) -> (Option<String>, Option<String>, Option<String>) {
        let p = link(query).unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(p.address, LINK_ADDR, "{query}");
        (p.amount, p.label, p.message)
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_owned())
    }

    #[test]
    fn link_unknown_parameters_are_ignored_unless_required() {
        // BIP-21: an unknown optional parameter (or a bare flag) is ignored...
        assert_eq!(
            fields("?amount=2&future=1&conf=6&bare"),
            (some("2"), None, None)
        );
        assert_eq!(
            fields("?reqConf=6"),
            (None, None, None),
            "no dash: optional"
        );
        // ...an unknown required one (`req-`) refuses the link.
        for q in ["?req-foo=1", "?req-", "?amount=1&req-x=2", "?req-amount=1"] {
            assert!(link(q).is_err(), "{q}");
        }
    }

    #[test]
    fn link_message_is_read_and_optional() {
        assert_eq!(
            fields("?message=thanks%20for%20lunch"),
            (None, None, some("thanks for lunch"))
        );
        // Last one wins, like label.
        assert_eq!(fields("?message=a&message=b"), (None, None, some("b")));
    }

    #[test]
    fn link_duplicate_label_last_wins_but_amount_must_be_single() {
        assert_eq!(fields("?label=a&label=b"), (None, some("b"), None));
        // Two amounts are ambiguous between wallets: refused, even blank.
        for q in [
            "?amount=1&amount=2",
            "?amount=1&amount=1",
            "?amount=&amount=5",
        ] {
            assert!(link(q).is_err(), "{q}");
        }
    }

    #[test]
    fn link_trailing_question_mark_and_empty_pairs_are_skipped() {
        assert_eq!(fields("?"), (None, None, None));
        assert_eq!(fields("?amount=1&"), (some("1"), None, None));
        assert_eq!(fields("?&&amount=1&&label=x"), (some("1"), some("x"), None));
        // `amount` without `=` is a bare flag: ignored, like any other.
        assert_eq!(fields("?amount"), (None, None, None));
    }

    #[test]
    fn link_bad_percent_escapes_pass_through() {
        // A `%` that is not a hex pair stays as typed ("100%" off...).
        assert_eq!(fields("?label=100%"), (None, some("100%"), None));
        assert_eq!(fields("?label=%ZZ%4"), (None, some("%ZZ%4"), None));
        assert_eq!(fields("?amount=%ZZ"), (some("%ZZ"), None, None));
        // Bytes that are not UTF-8 become U+FFFD; good escapes decode.
        assert_eq!(fields("?label=%FF"), (None, some("\u{FFFD}"), None));
        assert_eq!(fields("?label=caf%C3%A9"), (None, some("café"), None));
    }

    #[test]
    fn link_whitespace_is_kept_verbatim() {
        // The parser trims nothing (so render → parse round-trips); a
        // caller that shows or uses a value trims it.
        assert_eq!(
            fields("?amount=%201%20&label=%20rent%20"),
            (some(" 1 "), some(" rent "), None)
        );
        let p = PaymentUri::parse(&format!("raptoreum: {LINK_ADDR} ?label=x"))
            .unwrap_or_else(|e| panic!("spaced address: {e}"));
        assert_eq!(p.address, format!(" {LINK_ADDR} "));
    }

    #[test]
    fn link_scheme_case_is_ignored_and_rendered_lowercase() {
        for prefix in ["RAPTOREUM:", "rApToReUm:"] {
            let p = PaymentUri::parse(&format!("{prefix}{LINK_ADDR}?label=x"))
                .unwrap_or_else(|e| panic!("{prefix}: {e}"));
            assert_eq!(p.address, LINK_ADDR);
            assert_eq!(p.render(), format!("raptoreum:{LINK_ADDR}?label=x"));
        }
        for wrong in ["raptoreum", "raptor:x", " raptoreum:x", "RAPTOREUMx:"] {
            assert!(PaymentUri::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn link_refusals_are_typed_for_the_gui() {
        use super::PaymentUriError as E;
        let refused = |s: &str| PaymentUri::parse_link(s).err();
        assert_eq!(refused("bitcoin:x"), Some(E::NotALink));
        assert_eq!(refused("raptoreum:?amount=1"), Some(E::NoAddress));
        assert_eq!(
            refused(&format!("raptoreum:{LINK_ADDR}?req-x")),
            Some(E::UnknownRequirement("req-x".to_owned()))
        );
        assert_eq!(
            refused(&format!("raptoreum:{LINK_ADDR}?amount=1&amount=1")),
            Some(E::AmountRepeated)
        );
        // `parse` refuses exactly what `parse_link` refuses.
        assert!(matches!(
            PaymentUri::parse("raptoreum:?x"),
            Err(DecodeError::Invalid(m)) if m == "no address after the raptoreum: scheme"
        ));
    }

    // P6-FIN (Fable 004): input edges never panic.

    #[test]
    fn empty_b58check_payload_is_rejected_not_panicked() {
        // "3QJmnh" is the base58Check encoding of the EMPTY string (a
        // 4-byte checksum over 0 payload bytes): b58check_decode accepts
        // it, and parse must reject the 0-byte payload with a typed error,
        // never index out of bounds.
        for params in [&Params::MAINNET, &Params::REGTEST] {
            assert!(Address::parse("3QJmnh", params).is_err());
            assert!(wif_parse("3QJmnh", params).is_err());
        }
    }

    #[test]
    fn wif_length_bound_rejects_huge_paste_at_once() {
        // P6-SMALL1 (P6-FIN-R): the bound fires BEFORE the quadratic
        // base58 decode — a 10,000-character paste is refused at once,
        // with the same error kind a malformed WIF gets (DecodeError::Invalid).
        let huge = "K".repeat(10_000);
        for params in [&Params::MAINNET, &Params::REGTEST] {
            let err = wif_parse(&huge, params).unwrap_err();
            assert!(
                matches!(&err, DecodeError::Invalid(msg) if msg.contains("maximum is 52")),
                "huge paste must hit the length bound: {err:?}"
            );
        }
        // 52 is the bound, not 51: the mainnet fixture's compressed WIF is
        // exactly 52 characters and still parses, as does the regtest one.
        let main_wif = &json_string_fields(&read_vector("mainnet.json"), "wif")[0];
        let reg_wif = &json_string_fields(&read_vector("regtest.json"), "wif")[0];
        assert_eq!(main_wif.chars().count(), 52);
        assert!(wif_parse(main_wif, &Params::MAINNET).is_ok());
        assert!(wif_parse(reg_wif, &Params::REGTEST).is_ok());
    }

    #[test]
    fn b58check_payloads_other_than_21_bytes_rejected() {
        // Every base58Check string whose payload is not exactly 21 bytes is
        // an error, on both networks (checked BEFORE the prefix is read).
        for len in (0..=20u8).chain(22..=40) {
            let payload = vec![0u8; len as usize];
            let s = b58check_encode(&payload);
            assert!(
                Address::parse(&s, &Params::MAINNET).is_err(),
                "mainnet len {len} must be rejected"
            );
            assert!(
                Address::parse(&s, &Params::REGTEST).is_err(),
                "regtest len {len} must be rejected"
            );
        }
    }

    #[test]
    fn overlong_input_is_refused_before_any_decode() {
        // b58_decode is quadratic in the length; a multi-megabyte paste on
        // the UI thread must be refused fast, not decoded.
        let big = "a".repeat(1_000_000);
        let start = std::time::Instant::now();
        let err =
            Address::parse(&big, &Params::MAINNET).expect_err("a 1 MB string must be refused");
        let elapsed = start.elapsed();
        match err {
            DecodeError::Invalid(msg) => assert!(
                msg.contains("90"),
                "the refusal must name the bound: {msg:?}"
            ),
            other => panic!("unexpected error kind: {other:?}"),
        }
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "refusal must be fast, took {elapsed:?}"
        );
    }
}
