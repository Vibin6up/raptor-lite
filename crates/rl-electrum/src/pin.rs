//! TLS certificate pinning, trust on first use per server (P6-V31, the owner
//! 11-22; PLAN §5.11).
//!
//! The transport still accepts any certificate *chain* (no public CA is
//! consulted, [`crate::UntrustedServerCert`]); what it now checks is the
//! leaf's **key**. After the handshake the leaf's SubjectPublicKeyInfo is
//! hashed ([`spki_fingerprint`]) and handed to a [`TlsPins`] policy (the
//! app's pin store lives in `rl-core`). The policy records the key at the
//! first connection to a server, lets a matching key through, and refuses a
//! changed one with a [`CertRefused`], which reaches the caller inside the
//! existing [`ElectrumError::Tls`] variant (no new error variant). The
//! caller treats a refused server exactly like an unreachable one.
//!
//! The SPKI, not the whole certificate, is hashed so a renewal that keeps
//! the key (new serial, new dates, same key) still matches.

use rl_primitives::hash::sha256;

use crate::error::ElectrumError;

/// Why a [`TlsPins`] policy refused a server's TLS key. Carried boxed in
/// [`ElectrumError::Tls`]; read it back with [`CertRefused::from_error`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CertRefused {
    /// The server's key differs from every pinned one (the recorded
    /// first-use or trusted key, and the fingerprints the app ships for a
    /// curated server); `pinned` is the first of them.
    #[error("the TLS certificate of {server} changed (pinned key {pinned}, offered key {seen})")]
    Changed {
        /// `host:port` as dialed.
        server: String,
        /// The pinned SPKI SHA-256 (lowercase 64-hex).
        pinned: String,
        /// The offered SPKI SHA-256 (lowercase 64-hex).
        seen: String,
    },
    /// The server has no pin, and the pin store is damaged, so a first-use
    /// key can't be recorded: the server is refused rather than trusted
    /// unrecorded (fail closed; the damaged file is never overwritten).
    #[error(
        "the TLS certificate of {server} can't be checked: the saved certificate pins are damaged"
    )]
    PinsDamaged {
        /// `host:port` as dialed.
        server: String,
        /// The offered SPKI SHA-256 (lowercase 64-hex).
        seen: String,
    },
    /// The server has no pin, and its first-use key can't be saved (the pin
    /// store can't be written: a read-only or full data folder, a failed
    /// rename): the server is refused rather than trusted unrecorded, since
    /// an unrecorded first use would let any key through on every
    /// connection (fail closed, P6-X08).
    #[error("the TLS certificate of {server} can't be checked: its first-use key can't be saved")]
    PinsUnsaved {
        /// `host:port` as dialed.
        server: String,
        /// The offered SPKI SHA-256 (lowercase 64-hex).
        seen: String,
    },
}

impl CertRefused {
    /// The `host:port` the refusal is about.
    #[must_use]
    pub fn server(&self) -> &str {
        match self {
            Self::Changed { server, .. }
            | Self::PinsDamaged { server, .. }
            | Self::PinsUnsaved { server, .. } => server,
        }
    }

    /// The SPKI SHA-256 the server offered (lowercase 64-hex).
    #[must_use]
    pub fn seen(&self) -> &str {
        match self {
            Self::Changed { seen, .. }
            | Self::PinsDamaged { seen, .. }
            | Self::PinsUnsaved { seen, .. } => seen,
        }
    }

    /// The refusal inside `e`, when `e` is an [`ElectrumError::Tls`] carrying
    /// one (any other error is `None`).
    #[must_use]
    pub fn from_error(e: &ElectrumError) -> Option<&Self> {
        match e {
            ElectrumError::Tls(inner) => inner.downcast_ref::<Self>(),
            _ => None,
        }
    }
}

/// A TLS pin policy: decides, per server, whether the key a server offered
/// may be used. The transport calls [`TlsPins::check`] once per TLS
/// connection, after the handshake and before any request is sent.
pub trait TlsPins: Send + Sync {
    /// `Ok(())` lets the connection go on (a first use the policy recorded,
    /// or a matching pin); `Err` refuses it. `spki_sha256` is the leaf's
    /// [`spki_fingerprint`].
    fn check(&self, host: &str, port: u16, spki_sha256: &str) -> Result<(), CertRefused>;
}

/// The SHA-256 of a DER certificate's SubjectPublicKeyInfo (the whole SPKI
/// element, tag and length included: the same bytes
/// `openssl x509 -pubkey | openssl pkey -pubin -outform der` hashes), as a
/// lowercase 64-char hex string. `None` when the bytes don't parse as an
/// X.509 certificate far enough to reach the SPKI (AGENTS.md rule 5: a
/// malformed certificate is a `None`, never a panic).
#[must_use]
pub fn spki_fingerprint(cert_der: &[u8]) -> Option<String> {
    spki_der(cert_der).map(|spki| hex_lower(&sha256(spki)))
}

/// The SPKI element of a DER certificate:
/// `Certificate ::= SEQUENCE { tbsCertificate SEQUENCE { [0] version
/// OPTIONAL, serialNumber INTEGER, signature SEQUENCE, issuer SEQUENCE,
/// validity SEQUENCE, subject SEQUENCE, subjectPublicKeyInfo SEQUENCE, ... },
/// ... }` (RFC 5280 §4.1).
fn spki_der(cert: &[u8]) -> Option<&[u8]> {
    const SEQUENCE: u8 = 0x30;
    const INTEGER: u8 = 0x02;
    const VERSION_TAG: u8 = 0xa0; // [0] EXPLICIT, constructed
    let (tag, _, cert_body, _) = der_tlv(cert)?;
    if tag != SEQUENCE {
        return None;
    }
    let (tag, _, tbs, _) = der_tlv(cert_body)?;
    if tag != SEQUENCE {
        return None;
    }
    let (mut tag, _, _, mut rest) = der_tlv(tbs)?;
    if tag == VERSION_TAG {
        (tag, _, _, rest) = der_tlv(rest)?;
    }
    if tag != INTEGER {
        return None; // serialNumber
    }
    // signature, issuer, validity, subject: four SEQUENCEs to skip.
    for _ in 0..4 {
        let (t, _, _, r) = der_tlv(rest)?;
        if t != SEQUENCE {
            return None;
        }
        rest = r;
    }
    let (tag, spki, _, _) = der_tlv(rest)?;
    (tag == SEQUENCE).then_some(spki)
}

/// One parsed DER element: `(tag, whole element, content, rest of the buffer)`.
type Tlv<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

/// One DER TLV at the front of `buf`: `(tag, whole element, content, rest)`.
/// Single-byte tags only (every X.509 field this walk reads has one) and
/// definite lengths of at most 4 length bytes; anything else, or a length
/// past the buffer, is `None`.
fn der_tlv(buf: &[u8]) -> Option<Tlv<'_>> {
    let (&tag, after_tag) = buf.split_first()?;
    if tag & 0x1f == 0x1f {
        return None; // high-tag-number form
    }
    let (&l0, after_len0) = after_tag.split_first()?;
    let (len, body) = if l0 < 0x80 {
        (usize::from(l0), after_len0)
    } else {
        let n = usize::from(l0 & 0x7f);
        if n == 0 || n > 4 {
            return None; // indefinite, or absurdly long
        }
        let len_bytes = after_len0.get(..n)?;
        let mut len = 0usize;
        for &b in len_bytes {
            len = (len << 8) | usize::from(b);
        }
        (len, after_len0.get(n..)?)
    };
    let content = body.get(..len)?;
    let rest = body.get(len..)?;
    let header = buf.len() - body.len();
    let whole = buf.get(..header + len)?;
    Some((tag, whole, content, rest))
}

/// Lowercase hex of `bytes` (plain order: a fingerprint, not a consensus
/// hash, so no display reversal applies — AGENTS.md rule 7).
fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junk_is_none_never_a_panic() {
        assert_eq!(spki_fingerprint(&[]), None);
        assert_eq!(spki_fingerprint(&[0x30]), None);
        assert_eq!(
            spki_fingerprint(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]),
            None
        );
        assert_eq!(spki_fingerprint(&[0x30, 0x80, 0x00, 0x00]), None);
        assert_eq!(spki_fingerprint(b"hello world"), None);
        // A truncated real-shaped prefix: SEQUENCE { SEQUENCE { INTEGER } }.
        assert_eq!(
            spki_fingerprint(&[0x30, 0x05, 0x30, 0x03, 0x02, 0x01, 0x01]),
            None
        );
    }
}
