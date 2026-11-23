//! Payload codecs for every message command raptor-lite implements, plus
//! lossless pass-through for unknown commands (spec 10 §3.10: "politely
//! ignore" — preserve the raw payload, forward it, raise no error).

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};

use crate::cmd::{Command, names};
use crate::cs::{read_compact_size, write_compact_size};
use crate::discovery::{FilterAdd, FilterLoad, GetBlocks, GetHeaders, Inv, MerkleBlock};
use crate::finality::{Clsig, IsLock, IsLockPayload, IsdLock};
use crate::mn::bounded_capacity;
use crate::mn::{GetMnListD, MnListDiff};
use crate::session::{Address, Reject, Version};
use crate::spork::{GetSporks, Spork};

/// A decoded message payload.
///
/// [`Payload::Unknown`] carries commands raptor-lite does not implement
/// (including all Raptoreum LLMQ/DKG traffic) with the raw payload bytes
/// preserved so the frame round-trips byte-identically.
#[derive(Clone, Debug)]
pub enum Payload {
    /// `version` handshake.
    Version(Version),
    /// `verack` (empty payload).
    VerAck,
    /// `addr` peer list.
    Addr(Vec<Address>),
    /// `getaddr` (empty payload).
    GetAddr,
    /// `ping` nonce.
    Ping(u64),
    /// `pong` nonce.
    Pong(u64),
    /// `reject` report.
    Reject(Reject),
    /// `inv` inventory.
    Inv(Vec<Inv>),
    /// `getdata` request.
    GetData(Vec<Inv>),
    /// `notfound` response.
    Notfound(Vec<Inv>),
    /// `getblocks`.
    GetBlocks(GetBlocks),
    /// `getheaders`.
    GetHeaders(GetHeaders),
    /// `headers` batch.
    ///
    /// Wire form: a compact-size count, then one 81-byte entry per header —
    /// the 80-byte block header plus a compact-size `nTx` that must always
    /// be zero. Core replies to `getheaders` with `vector<CBlock>` ("we must
    /// use CBlocks, as CBlockHeaders won't include the 0x00 nTx count at the
    /// end", `net_processing.cpp`), so header-only blocks carry an `nTx = 0`
    /// trailer. A non-zero `nTx` is rejected at decode (see ERRATA).
    Headers(Vec<rl_primitives::block::BlockHeader>),
    /// `sendheaders` (empty payload).
    SendHeaders,
    /// `mempool` (empty payload).
    Mempool,
    /// `tx` transaction.
    Tx(rl_primitives::tx::RawTx),
    /// `merkleblock`.
    MerkleBlock(MerkleBlock),
    /// `filterload` (BIP37).
    FilterLoad(FilterLoad),
    /// `filteradd` (BIP37).
    FilterAdd(FilterAdd),
    /// `filterclear` (BIP37, empty payload).
    FilterClear,
    /// `getmnlistd` (spec 08; note Core's spelling — see ERRATA).
    GetMnListD(GetMnListD),
    /// `mnlistdiff` (spec 08).
    MnListDiff(MnListDiff),
    /// `getsporks` (spec 07, empty payload).
    GetSporks(GetSporks),
    /// `spork` (spec 07).
    Spork(Spork),
    /// `clsig` ChainLock signature (spec 09).
    Clsig(Clsig),
    /// `islock`/`isdlock` InstantSend lock (spec 09).
    IsLock(IsLockPayload),
    /// Unknown command: raw payload preserved for lossless forwarding.
    Unknown {
        /// Raw payload bytes, exactly as received.
        raw: Vec<u8>,
    },
}

impl Payload {
    /// Decode the payload of `cmd`.
    ///
    /// Unknown commands never error: they become [`Payload::Unknown`] with
    /// the raw bytes preserved (spec 10 §3.10).
    pub fn decode(cmd: &Command, bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut d = Decoder::new(bytes);
        let p = match cmd.as_str() {
            names::VERSION => Payload::Version(Version::decode(&mut d)?),
            names::VERACK => {
                check_empty(&mut d, "verack")?;
                Payload::VerAck
            }
            names::ADDR => Payload::Addr(read_vec(&mut d, Address::decode, "addr", MAX_VEC)?),
            names::GETADDR => {
                check_empty(&mut d, "getaddr")?;
                Payload::GetAddr
            }
            names::PING => Payload::Ping(d.u64()?),
            names::PONG => Payload::Pong(d.u64()?),
            names::REJECT => Payload::Reject(Reject::decode(&mut d)?),
            names::INV => Payload::Inv(read_vec(&mut d, Inv::decode, "inv", MAX_INV_SZ)?),
            names::GETDATA => {
                Payload::GetData(read_vec(&mut d, Inv::decode, "getdata", MAX_INV_SZ)?)
            }
            names::NOTFOUND => {
                Payload::Notfound(read_vec(&mut d, Inv::decode, "notfound", MAX_INV_SZ)?)
            }
            names::GETBLOCKS => Payload::GetBlocks(GetBlocks::decode(&mut d)?),
            names::GETHEADERS => Payload::GetHeaders(GetHeaders::decode(&mut d)?),
            names::HEADERS => Payload::Headers(read_headers(&mut d)?),
            names::SENDHEADERS => {
                check_empty(&mut d, "sendheaders")?;
                Payload::SendHeaders
            }
            names::MEMPOOL => {
                check_empty(&mut d, "mempool")?;
                Payload::Mempool
            }
            names::TX => Payload::Tx(rl_primitives::tx::RawTx::decode(&mut d)?),
            names::MERKLEBLOCK => Payload::MerkleBlock(MerkleBlock::decode(&mut d)?),
            names::FILTERLOAD => Payload::FilterLoad(FilterLoad::decode(&mut d)?),
            names::FILTERADD => Payload::FilterAdd(FilterAdd::decode(&mut d)?),
            names::FILTERCLEAR => {
                check_empty(&mut d, "filterclear")?;
                Payload::FilterClear
            }
            names::GETMNLISTD => Payload::GetMnListD(GetMnListD::decode(&mut d)?),
            names::MNLISTDIFF => Payload::MnListDiff(MnListDiff::decode(&mut d)?),
            names::GETSPORKS => {
                check_empty(&mut d, "getsporks")?;
                Payload::GetSporks(GetSporks)
            }
            names::SPORK => Payload::Spork(Spork::decode(&mut d)?),
            names::CLSIG => Payload::Clsig(Clsig::decode(&mut d)?),
            // Core broadcasts EVERY lock under `islock`
            // (`net_processing.cpp:1679`), including deterministic locks,
            // so `islock` carries BOTH wire forms: try the legacy `CIsLock`
            // (no version byte) first and take it only if it consumes
            // every byte, otherwise decode `CInstantSendLock` (version
            // byte + cycle hash). This cannot misread: a deterministic
            // lock's version byte reads as count 1, which fixes
            // legacy's length at 165, while deterministic locks are 198
            // or more. `isdlock` stays deterministic-only.
            names::ISLOCK => {
                // Probe first: is this payload exactly the legacy form?
                // (Decoding through the probe keeps `d` untouched so the
                // trailing-bytes check below still applies to the real
                // decode.)
                let mut probe = Decoder::new(bytes);
                let legacy_exact = IsLock::decode(&mut probe).is_ok_and(|_| probe.is_finished());
                if legacy_exact {
                    Payload::IsLock(IsLockPayload::IsLock(IsLock::decode(&mut d)?))
                } else {
                    Payload::IsLock(IsLockPayload::IsdLock(IsdLock::decode(&mut d)?))
                }
            }
            names::ISDLOCK => Payload::IsLock(IsLockPayload::IsdLock(IsdLock::decode(&mut d)?)),
            // Spec 10 §3.10: unknown commands are ignored politely — keep
            // the raw bytes for forwarding, raise no error.
            _ => {
                return Ok(Payload::Unknown {
                    raw: bytes.to_vec(),
                });
            }
        };
        if !d.is_finished() {
            return Err(DecodeError::Invalid(format!(
                "{} trailing byte(s) after {} payload",
                d.remaining(),
                cmd.as_str(),
            )));
        }
        Ok(p)
    }

    /// Encode to a fresh buffer (infallible for in-tree types).
    pub fn to_vec(&self) -> Result<Vec<u8>, EncodeError> {
        let mut e = Encoder::new();
        self.encode(&mut e)?;
        Ok(e.finish())
    }
}

impl Encodable for Payload {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        match self {
            Payload::Version(v) => v.encode(e),
            Payload::VerAck
            | Payload::GetAddr
            | Payload::SendHeaders
            | Payload::Mempool
            | Payload::FilterClear => Ok(()),
            Payload::Addr(a) => {
                write_compact_size(e, a.len() as u64)?;
                for x in a {
                    x.encode(e)?;
                }
                Ok(())
            }
            Payload::Ping(n) | Payload::Pong(n) => {
                e.u64(*n);
                Ok(())
            }
            Payload::Reject(r) => r.encode(e),
            Payload::Inv(v) | Payload::GetData(v) | Payload::Notfound(v) => {
                write_compact_size(e, v.len() as u64)?;
                for x in v {
                    x.encode(e)?;
                }
                Ok(())
            }
            Payload::GetBlocks(g) => g.encode(e),
            Payload::GetHeaders(g) => g.encode(e),
            Payload::Headers(h) => {
                write_compact_size(e, h.len() as u64)?;
                for x in h {
                    x.encode(e)?;
                    // Core serializes `headers` replies as `vector<CBlock>`:
                    // every entry carries the header plus an `nTx` count that
                    // is always zero (header-only blocks).
                    write_compact_size(e, 0)?;
                }
                Ok(())
            }
            Payload::Tx(t) => t.encode(e),
            Payload::MerkleBlock(m) => m.encode(e),
            Payload::FilterLoad(f) => f.encode(e),
            Payload::FilterAdd(f) => f.encode(e),
            Payload::GetMnListD(g) => g.encode(e),
            Payload::MnListDiff(m) => m.encode(e),
            Payload::GetSporks(_) => Ok(()),
            Payload::Spork(s) => s.encode(e),
            Payload::Clsig(c) => c.encode(e),
            Payload::IsLock(l) => l.encode(e),
            Payload::Unknown { raw } => {
                for &b in raw {
                    e.u8(b);
                }
                Ok(())
            }
        }
    }
}

/// The general list-count bound for `read_vec` users without a Core limit.
const MAX_VEC: u64 = 1_000_000;
/// Core's `MAX_INV_SZ`: the most entries an `inv`, `getdata` or `notfound`
/// carries (finding 043a).
const MAX_INV_SZ: u64 = 50_000;
/// Core's `MAX_HEADERS_RESULTS`: the most headers one `headers` reply
/// carries (finding 043a). An honest sync burst is exactly this long.
const MAX_HEADERS_RESULTS: u64 = 2_000;

/// Read a compact-size-prefixed vector of `Decodable` items, at most `max`.
fn read_vec<T: Decodable>(
    d: &mut Decoder,
    decode_one: fn(&mut Decoder) -> Result<T, DecodeError>,
    what: &str,
    max: u64,
) -> Result<Vec<T>, DecodeError> {
    let n = read_compact_size(d)?;
    if n > max {
        return Err(DecodeError::Invalid(format!(
            "too many {what} entries ({n}); max is {max}"
        )));
    }
    (0..n).map(|_| decode_one(d)).collect()
}

/// Read a `headers` payload.
///
/// Wire form (Raptoreum Core, `net_processing.cpp`): the reply is a
/// `vector<CBlock>` — a compact-size count, then one 81-byte entry per
/// header (the 80-byte block header plus a compact-size `nTx`, always zero
/// for header-only blocks; "we must use CBlocks, as CBlockHeaders won't
/// include the 0x00 nTx count at the end"). A non-zero `nTx` names the
/// offending entry and fails the whole payload: Core only ever sends
/// header-only blocks here (see ERRATA).
fn read_headers(d: &mut Decoder) -> Result<Vec<rl_primitives::block::BlockHeader>, DecodeError> {
    let n = read_compact_size(d)?;
    if n > MAX_HEADERS_RESULTS {
        return Err(DecodeError::Invalid(format!(
            "too many headers entries ({n}); max is {MAX_HEADERS_RESULTS}"
        )));
    }
    // F21: bound by the frame (an entry is 80 header bytes + at least the
    // 1-byte compact-size nTx).
    let mut out = Vec::with_capacity(bounded_capacity(n, d.remaining(), 81));
    for i in 0..n {
        let h = rl_primitives::block::BlockHeader::decode(d)?;
        let ntx = read_compact_size(d)?;
        if ntx != 0 {
            return Err(DecodeError::Invalid(format!(
                "headers entry {i}: nTx = {ntx} (Core sends header-only blocks, nTx must be 0)"
            )));
        }
        out.push(h);
    }
    Ok(out)
}

/// Check that an empty-payload command carried no bytes.
fn check_empty(d: &mut Decoder, what: &str) -> Result<(), DecodeError> {
    if d.is_finished() {
        Ok(())
    } else {
        Err(DecodeError::Invalid(format!(
            "{what} payload must be empty ({} byte(s) present)",
            d.remaining()
        )))
    }
}
