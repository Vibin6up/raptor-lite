//! P3-H11 (Fable F21) — bounded decoder pre-allocations.
//!
//! Every list-count decoder caps its `Vec::with_capacity` at
//! `bounded_capacity(count, remaining, min_elem)`, so a maximal count prefix
//! with no elements fails fast with `DecodeError::Truncated` instead of
//! reserving hundreds of MB first (a 4 MiB frame can name 1,000,000
//! elements). Decoding results are unchanged — see
//! `mnlistdiff_round_trip_unchanged` and the vector suite.
//!
//! P3-H11-F1: the bound itself is pinned by a Linux VmPeak regression test
//! (`allocation_bound_pinned_by_vmpeak`): the Truncated assertions above
//! cannot distinguish a capped from an unbounded reservation, because both
//! return the same error after the unbounded code has reserved first.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rl_p2p::cmd::Command;
use rl_p2p::finality::{IsLock, IsdLock};
use rl_p2p::mn::{CbTx, DynamicBitset, MnListDiff, QuorumRef, QuorumUpdateVoteVec, SmlEntry};
use rl_p2p::payload::Payload;
use rl_p2p::pmt::PartialMerkleTree;
use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;

/// The list-count bound shared by every decoder under test.
const MAX_COUNT: u64 = 1_000_000;

/// Compact-size encoding (the crate's `cs` helpers are `pub(crate)`).
fn cs(n: u64) -> Vec<u8> {
    if n < 0xfd {
        vec![n as u8]
    } else if n <= 0xffff {
        let mut b = vec![0xfd];
        b.extend_from_slice(&(n as u16).to_le_bytes());
        b
    } else if n <= 0xffff_ffff {
        let mut b = vec![0xfe];
        b.extend_from_slice(&(n as u32).to_le_bytes());
        b
    } else {
        let mut b = vec![0xff];
        b.extend_from_slice(&n.to_le_bytes());
        b
    }
}

fn assert_truncated<T: Decodable + std::fmt::Debug>(what: &str, bytes: &[u8]) {
    let err = T::decode(&mut Decoder::new(bytes)).unwrap_err();
    assert!(
        matches!(err, DecodeError::Truncated { .. }),
        "{what}: expected Truncated for a maximal count prefix with no elements, got {err:?}"
    );
}

#[test]
fn cbtx_maximal_extra_length_is_truncated() {
    // n32bitVersion = (rtype 1 << 16) | version 3 → the extra payload is
    // present; then an empty tx and the maximal extra length.
    let mut b = Vec::new();
    b.extend_from_slice(&((1u32 << 16) | 3).to_le_bytes());
    b.push(0); // vin cs 0
    b.push(0); // vout cs 0
    b.extend_from_slice(&0u32.to_le_bytes()); // lock_time
    b.extend(cs(MAX_COUNT));
    assert_truncated::<CbTx>("cbtx extra", &b);
}

#[test]
fn dynbitset_maximal_bit_count_is_truncated() {
    // Maximal bit count (MAX_LIST_COUNT * 8) names 1,000,000 bytes.
    assert_truncated::<DynamicBitset>("dynbitset", &cs(8_000_000));
}

#[test]
fn vote_vec_maximal_count_is_truncated() {
    assert_truncated::<QuorumUpdateVoteVec>("quorum update votes", &cs(MAX_COUNT));
}

#[test]
fn islock_maximal_input_count_is_truncated() {
    assert_truncated::<IsLock>("islock inputs", &cs(MAX_COUNT));
}

#[test]
fn isdlock_maximal_input_count_is_truncated() {
    let mut b = vec![1u8]; // version
    b.extend(cs(MAX_COUNT));
    assert_truncated::<IsdLock>("isdlock inputs", &b);
}

#[test]
fn pmt_maximal_hash_count_is_truncated() {
    let mut b = 0u32.to_le_bytes().to_vec(); // total_transactions
    b.extend(cs(1 << 20)); // maximal hash count (MAX_PMT_HASHES)
    assert_truncated::<PartialMerkleTree>("pmt hashes", &b);
}

#[test]
fn pmt_maximal_flag_byte_count_is_truncated() {
    let mut b = 0u32.to_le_bytes().to_vec(); // total_transactions
    b.push(0); // hashes cs 0
    b.extend(cs(1 << 17)); // maximal flag bytes ((1 << 20) / 8)
    assert_truncated::<PartialMerkleTree>("pmt flag bytes", &b);
}

// P6-G18 (finding 043a): Core sends at most 2,000 headers (MAX_HEADERS_RESULTS)
// and 50,000 inv entries (MAX_INV_SZ); a count above that is refused before
// any element is read.

fn assert_invalid_count(cmd: &str, bytes: &[u8]) {
    let err = Payload::decode(&Command::new(cmd).unwrap(), bytes).unwrap_err();
    assert!(
        matches!(&err, DecodeError::Invalid(m) if m.contains("too many")),
        "{cmd}: expected the count error, got {err:?}"
    );
}

#[test]
fn headers_maximal_count_is_invalid() {
    // The old 1,000,000 cap let this prefix through to Truncated; the
    // count is now refused outright.
    assert_invalid_count("headers", &cs(MAX_COUNT));
}

#[test]
fn headers_over_core_max_is_invalid() {
    assert_invalid_count("headers", &cs(2_001));
}

#[test]
fn honest_2000_header_burst_decodes() {
    let mut b = cs(2_000);
    for _ in 0..2_000 {
        b.extend_from_slice(&[0u8; 80]); // header
        b.push(0); // nTx = 0
    }
    match Payload::decode(&Command::new("headers").unwrap(), &b).unwrap() {
        Payload::Headers(hs) => assert_eq!(hs.len(), 2_000),
        other => panic!("expected headers, got {other:?}"),
    }
}

#[test]
fn inv_family_over_core_max_is_invalid() {
    for cmd in ["inv", "getdata", "notfound"] {
        assert_invalid_count(cmd, &cs(50_001));
    }
    // 50,000 entries still decode (36 bytes each: type + hash).
    let mut b = cs(50_000);
    for _ in 0..50_000 {
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[0u8; 32]);
    }
    match Payload::decode(&Command::new("inv").unwrap(), &b).unwrap() {
        Payload::Inv(v) => assert_eq!(v.len(), 50_000),
        other => panic!("expected inv, got {other:?}"),
    }
}

// P6-G18 (finding 043a): the scan worker's read buffer.

const FR_MAGIC: [u8; 4] = [0xfa, 0xbf, 0xb5, 0xda];

fn encoded(magic: [u8; 4], cmd: &str, payload: Vec<u8>) -> Vec<u8> {
    rl_p2p::framing::Frame::new(magic, Command::new(cmd).unwrap(), payload)
        .unwrap()
        .encode()
}

/// One 4 MiB frame, then 100,000 empty frames with valid checksums.
fn hostile_stream() -> (Vec<u8>, usize) {
    let mut s = encoded(FR_MAGIC, "zzz", vec![7u8; 4 * 1024 * 1024]);
    let empty = encoded(FR_MAGIC, "zzz", Vec::new());
    for _ in 0..100_000 {
        s.extend_from_slice(&empty);
    }
    (s, 100_001)
}

#[test]
fn frame_reader_big_frame_then_tiny_frames_is_linear() {
    use rl_p2p::peer::transport::FrameReader;
    let (stream, want) = hostile_stream();
    let mut r = FrameReader::new(FR_MAGIC);
    r.read_target().extend_from_slice(&stream); // one buffer write
    let mut got = 0usize;
    while let Some(f) = r.take_frame().unwrap() {
        if got == 0 {
            assert_eq!(f.len(), 24 + 4 * 1024 * 1024);
        } else {
            assert_eq!(f.len(), 24);
        }
        got += 1;
    }
    assert_eq!(got, want);
    assert_eq!(r.pending(), 0);
    // The next read shrinks the buffer back after the large frame.
    r.read_target();
    // Deterministic work count instead of a wall-clock budget (P6-G18-R):
    // a cursor moves O(stream) bytes in total; a per-frame `drain` moves
    // the whole remaining buffer each frame (~120 GB for this stream).
    let moved = r.bytes_moved();
    assert!(
        moved <= 2 * stream.len() as u64,
        "{moved} bytes moved for a {}-byte stream (quadratic copying?)",
        stream.len()
    );
    assert!(r.capacity() <= 5 * 1024 * 1024, "capacity {}", r.capacity());
}

#[test]
fn frame_reader_socket_sized_reads_stay_bounded() {
    use rl_p2p::peer::transport::FrameReader;
    let (stream, want) = hostile_stream();
    let mut r = FrameReader::new(FR_MAGIC);
    let (mut off, mut got, mut max_cap) = (0usize, 0usize, 0usize);
    while off < stream.len() {
        // Emulate `read_buf`: fill at most the spare capacity.
        let target = r.read_target();
        let n = (target.capacity() - target.len()).min(stream.len() - off);
        target.extend_from_slice(&stream[off..off + n]);
        off += n;
        max_cap = max_cap.max(r.capacity());
        while r.take_frame().unwrap().is_some() {
            got += 1;
        }
    }
    assert_eq!(got, want);
    assert_eq!(r.pending(), 0);
    assert!(max_cap <= 5 * 1024 * 1024, "peak capacity {max_cap}");
    r.read_target();
    assert!(r.capacity() <= 5 * 1024 * 1024, "capacity {}", r.capacity());
}

#[test]
fn frame_reader_rejects_foreign_magic() {
    use rl_p2p::peer::transport::{FrameReader, TransportError};
    let mut r = FrameReader::new(FR_MAGIC);
    r.read_target()
        .extend_from_slice(&encoded([1, 2, 3, 4], "ping", 0u64.to_le_bytes().to_vec()));
    match r.take_frame() {
        Err(TransportError::BadMagic { got }) => assert_eq!(got, [1, 2, 3, 4]),
        other => panic!("expected BadMagic, got {other:?}"),
    }
}

#[test]
fn frame_reader_reassembles_a_split_frame_once() {
    use rl_p2p::peer::transport::FrameReader;
    let frame = encoded(FR_MAGIC, "ping", 9u64.to_le_bytes().to_vec());
    let mut r = FrameReader::new(FR_MAGIC);
    r.read_target().extend_from_slice(&frame[..10]);
    assert!(r.take_frame().unwrap().is_none());
    r.read_target().extend_from_slice(&frame[10..]);
    assert_eq!(r.take_frame().unwrap().as_deref(), Some(&frame[..]));
    assert!(r.take_frame().unwrap().is_none());
    assert_eq!(r.pending(), 0);
}

/// An `mnlistdiff` prefix: base + block hash, minimal PMT, minimal CbTx
/// (version 1, no extra), then the four list counts.
fn diff_prefix(n_del: u64, n_mns: u64, n_delq: u64, n_newq: u64) -> Vec<u8> {
    let mut b = vec![0u8; 64]; // base_block_hash + block_hash
    b.extend(0u32.to_le_bytes()); // mtree total_transactions
    b.push(0); // mtree hashes cs 0
    b.push(0); // mtree flags cs 0
    b.extend(1u32.to_le_bytes()); // cbtx n32bit_version = 1 (no extra)
    b.push(0); // vin cs 0
    b.push(0); // vout cs 0
    b.extend(0u32.to_le_bytes()); // lock_time
    b.extend(cs(n_del));
    b.extend(cs(n_mns));
    b.extend(cs(n_delq));
    b.extend(cs(n_newq));
    b
}

#[test]
fn mnlistdiff_maximal_deleted_mns_is_truncated() {
    assert_truncated::<MnListDiff>("deletedMNs", &diff_prefix(MAX_COUNT, 0, 0, 0));
}

#[test]
fn mnlistdiff_maximal_mn_list_is_truncated() {
    assert_truncated::<MnListDiff>("mnList", &diff_prefix(0, MAX_COUNT, 0, 0));
}

#[test]
fn mnlistdiff_maximal_deleted_quorums_is_truncated() {
    assert_truncated::<MnListDiff>("deletedQuorums", &diff_prefix(0, 0, MAX_COUNT, 0));
}

#[test]
fn mnlistdiff_maximal_new_quorums_is_truncated() {
    // The F21 headline: n_newq = 1,000,000 used to reserve ~300 MB before
    // failing. Assert the error, not memory.
    assert_truncated::<MnListDiff>("newQuorums", &diff_prefix(0, 0, 0, MAX_COUNT));
}

/// Capping the pre-allocation must not change decoding results: a normal
/// `mnlistdiff` still round-trips byte-for-byte.
#[test]
fn mnlistdiff_round_trip_unchanged() {
    let d = MnListDiff {
        base_block_hash: Hash256::of(b"base"),
        block_hash: Hash256::of(b"block"),
        mtree: PartialMerkleTree {
            total_transactions: 0,
            hashes: vec![],
            node_flags: vec![],
        },
        cb_tx: CbTx {
            n32bit_version: 1,
            vin: vec![],
            vout: vec![],
            lock_time: 0,
            extra: vec![],
        },
        deleted_mns: vec![Hash256::of(b"del-mn")],
        mn_list: vec![SmlEntry {
            pro_reg_tx_hash: Hash256::of(b"pro-reg"),
            confirmed_hash: Hash256::of(b"confirmed"),
            service: [7; 16],
            port: 12021,
            pub_key_operator: [9; 48],
            key_id_voting: [4; 20],
            is_valid: true,
        }],
        deleted_quorums: vec![QuorumRef {
            llmq_type: 100,
            hash: Hash256::of(b"quorum"),
        }],
        new_quorums: vec![],
    };
    let mut e = Encoder::new();
    d.encode(&mut e).unwrap();
    let bytes = e.finish();
    let back = MnListDiff::decode(&mut Decoder::new(&bytes)).unwrap();
    assert_eq!(d, back);
}
// ---------------------------------------------------------------------------
// P3-H11-F1 — the allocation bound, pinned in virtual memory
//
// The `Truncated` assertions above pass even if a cap is reverted to
// `Vec::with_capacity(count)`: the unbounded code reserves
// `count * sizeof(element)` first (n_newq = 1,000,000 -> ~381 MiB of VA for
// `FinalCommitment`) and only then returns the same error. On Linux each
// decoder is therefore re-run as a subprocess of this binary, decodes a
// 4 MiB hostile frame with its maximal count, and reports the VmPeak growth
// read from `/proc/self/status`; the parent asserts the growth stays within
// 32 MiB. VmPeak (not VmSize) is the metric: a reservation released when the
// decoded Vec drops would never show up in VmSize.
//
// Mutation check (P3-H11-R finding 1, see the F1 commit body): reverting the
// `new_quorums` cap to `Vec::with_capacity(n_newq as usize)` in a scratch
// copy turns `allocation_bound_pinned_by_vmpeak` red (~390,000 KiB growth).

#[cfg(target_os = "linux")]
mod vmpeak {
    use super::*;

    /// The allowed VmPeak growth per decode, in KiB (32 MiB).
    const MAX_GROWTH_KIB: u64 = 32 * 1024;

    /// The four `mnlistdiff` list counts with one field at its maximum —
    /// the `diff_prefix` helper already builds the rest of the frame.
    const CASES: &[&str] = &[
        "cbtx_extra",
        "dynbitset",
        "votes",
        "islock",
        "isdlock",
        "pmt_hashes",
        "pmt_flags",
        "headers",
        "del_mns",
        "mn_list",
        "del_quorums",
        "new_quorums",
    ];

    /// One 4 MiB hostile frame per cap site: the maximal count for that
    /// site, minimal everything else, padded to the frame cap.
    fn hostile_frame(which: &str) -> Vec<u8> {
        let mut b = match which {
            "cbtx_extra" => {
                let mut v = Vec::new();
                v.extend_from_slice(&((1u32 << 16) | 3).to_le_bytes()); // version 3, rtype 1
                v.push(0); // vin cs 0
                v.push(0); // vout cs 0
                v.extend_from_slice(&0u32.to_le_bytes()); // lock_time
                v.extend(cs(MAX_COUNT)); // extra payload length
                v
            }
            "dynbitset" => cs(8_000_000),
            "votes" => cs(MAX_COUNT),
            "islock" => cs(MAX_COUNT),
            "isdlock" => {
                let mut v = vec![1u8]; // version
                v.extend(cs(MAX_COUNT));
                v
            }
            "pmt_hashes" => {
                let mut v = 0u32.to_le_bytes().to_vec(); // total_transactions
                v.extend(cs(1 << 20)); // maximal hash count
                v
            }
            "pmt_flags" => {
                let mut v = 0u32.to_le_bytes().to_vec(); // total_transactions
                v.push(0); // hashes cs 0
                v.extend(cs(1 << 17)); // maximal flag bytes
                v
            }
            "headers" => cs(MAX_COUNT),
            "del_mns" => diff_prefix(MAX_COUNT, 0, 0, 0),
            "mn_list" => diff_prefix(0, MAX_COUNT, 0, 0),
            "del_quorums" => diff_prefix(0, 0, MAX_COUNT, 0),
            "new_quorums" => diff_prefix(0, 0, 0, MAX_COUNT),
            other => panic!("unknown probe case {other:?}"),
        };
        b.resize(4 * 1024 * 1024, 0);
        b
    }

    /// Decode the frame with the decoder under test and tag the outcome.
    ///
    /// With the frame padded to 4 MiB the decoder either completes (the
    /// named elements fit, for 1- to 3-byte elements) or runs out of bytes
    /// (`Truncated`, for the larger elements); `headers` refuses the count
    /// outright (P6-G18). These are legitimate; anything
    /// else is a harness bug and fails the child — an early unexpected error
    /// would make the growth measurement meaningless.
    fn decode_outcome(which: &str, frame: &[u8]) -> &'static str {
        let res: Result<(), DecodeError> = match which {
            "cbtx_extra" => CbTx::decode(&mut Decoder::new(frame)).map(|_| ()),
            "dynbitset" => DynamicBitset::decode(&mut Decoder::new(frame)).map(|_| ()),
            "votes" => QuorumUpdateVoteVec::decode(&mut Decoder::new(frame)).map(|_| ()),
            "islock" => IsLock::decode(&mut Decoder::new(frame)).map(|_| ()),
            "isdlock" => IsdLock::decode(&mut Decoder::new(frame)).map(|_| ()),
            "pmt_hashes" | "pmt_flags" => {
                PartialMerkleTree::decode(&mut Decoder::new(frame)).map(|_| ())
            }
            "headers" => Payload::decode(&Command::new("headers").unwrap(), frame).map(|_| ()),
            "del_mns" | "mn_list" | "del_quorums" | "new_quorums" => {
                MnListDiff::decode(&mut Decoder::new(frame)).map(|_| ())
            }
            _ => panic!("unknown probe case {which:?}"),
        };
        match res {
            Ok(()) => "ok",
            Err(DecodeError::Truncated { .. }) => "truncated",
            // P6-G18: `headers` now refuses a count above Core's 2,000
            // before reading any entry.
            Err(DecodeError::Invalid(m)) if which == "headers" && m.contains("too many") => {
                "refused"
            }
            Err(other) => panic!("{which}: unexpected decode error {other:?}"),
        }
    }

    /// One field of `/proc/self/status` in KiB (`VmPeak`, `VmSize`, ...).
    fn proc_status_kib(field: &str) -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find(|l| l.starts_with(field))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("missing {field} in /proc/self/status"))
    }

    /// Child half of the probe. Runs the named decode as a standalone
    /// subprocess (`<exe> vmpeak::alloc_probe_runner --exact --nocapture`
    /// plus `RL_P2P_ALLOC_PROBE=<case>`); inside the normal suite it does
    /// nothing and says so (`NOT-RUN:`, P6-V42, finding 070 item 5), so the
    /// gates' per-binary summary shows it as not run rather than passed.
    ///
    /// VmPeak is sampled before and after the decode. The test harness
    /// itself performs a fixed one-time VA spike at startup (~64 MiB in
    /// this environment), so the baseline is taken after the frame is
    /// built: only the decode's own growth is reported and asserted.
    #[test]
    fn alloc_probe_runner() {
        let Ok(which) = std::env::var("RL_P2P_ALLOC_PROBE") else {
            // Not a probe run (the normal suite): say so past libtest's
            // capture, not a silent pass.
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr().lock(),
                "NOT-RUN: alloc_probe_runner: probe child (RL_P2P_ALLOC_PROBE unset)"
            );
            return;
        };
        let frame = hostile_frame(&which); // 4 MiB: part of the baseline
        let base_peak = proc_status_kib("VmPeak:");
        let outcome = decode_outcome(&which, &frame);
        let peak = proc_status_kib("VmPeak:");
        println!(
            "ALLOC_PROBE {which} outcome={outcome} base_peak_kib={base_peak}              peak_kib={peak} growth_kib={}",
            peak.saturating_sub(base_peak)
        );
    }

    /// Parent half: one subprocess per cap site, each decoding its 4 MiB
    /// hostile frame; the VmPeak growth must stay within 32 MiB, or a
    /// decoder is pre-allocating past the frame again.

    // (protocol note: the parent spawns this binary once per cap site; each
    // child decodes its frame exactly once, so the VmPeak growth is the
    // decode's own reservation, not harness noise)
    #[test]
    fn allocation_bound_pinned_by_vmpeak() {
        let exe = std::env::current_exe().unwrap();
        for which in CASES {
            let out = std::process::Command::new(&exe)
                .args(["vmpeak::alloc_probe_runner", "--exact", "--nocapture"])
                .env("RL_P2P_ALLOC_PROBE", *which)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stdout
                .lines()
                .find(|l| l.starts_with("ALLOC_PROBE "))
                .unwrap_or_else(|| {
                    panic!(
                        "{which}: probe subprocess produced no ALLOC_PROBE line
                     --- stdout ---
{stdout}
--- stderr ---
{stderr}"
                    )
                });
            let growth_kib: u64 = line
                .split("growth_kib=")
                .nth(1)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                growth_kib <= MAX_GROWTH_KIB,
                "{which}: VmPeak grew {growth_kib} KiB (> {MAX_GROWTH_KIB} KiB) —                  a decoder pre-allocation escaped the frame bound"
            );
        }
    }
}
