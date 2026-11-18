//! P6-H1: `headers.dat` never counts zero headroom as records.
//!
//! A killed first sync used to brick the store: `open` and `append`
//! pre-grew the on-disk file with zero records and `flush` set the length
//! before writing the data, so a kill between the two left a sparse file
//! of zeros that the next open counted as real records — nothing links to
//! a zero header, so the fork probe and the driver could never recover.
//! These tests pin the new contract: the on-disk file is exactly the
//! written record count (headroom lives in the buffer only), and the
//! open-time repair drops whatever zero or unlinked tail an older build
//! or a torn flush left behind.
#![forbid(unsafe_code)]
// clippy's allow-unwrap-in-tests only covers code inside #[test] fns; the
// helpers in this file panic on broken fixtures, which is intended test
// behaviour.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::io::Seek;
use std::path::{Path, PathBuf};

use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_spv::store::{HeadersDat, Store};

const VECTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/headers");

/// Decode the first `n` records of `genesis_2100` (record 0 is the genesis
/// header, prev = null; consecutive records link).
fn chain(n: usize) -> Vec<BlockHeader> {
    let path = Path::new(VECTORS).join("genesis_2100.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse: {e}"));
    let hs = v["headers"].as_array().expect("headers array");
    assert!(hs.len() >= n, "vector file shorter than {n}");
    (0..n)
        .map(|i| {
            let hex = hs[i]["header"].as_str().expect("header hex");
            let mut raw = [0u8; 80];
            for j in 0..80 {
                raw[j] = u8::from_str_radix(&hex[2 * j..2 * j + 2], 16).expect("hex byte");
            }
            BlockHeader::decode(&mut Decoder::new(&raw))
                .unwrap_or_else(|e| panic!("decode @record {i}: {e}"))
        })
        .collect()
}

fn test_dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/p6h1-tests")
        .join(name);
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("create test dir");
    d
}

/// Extend a file (or create it) to exactly `records` zero-byte records.
/// The missing `truncate` is deliberate: an existing file's data is kept
/// and only its length changes (that IS the torn shape under test).
#[allow(clippy::suspicious_open_options)]
fn zero_out(path: &Path, records: u64) {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .expect("open for zero fill");
    f.set_len(records * 80).expect("set_len");
    let _ = f.seek(std::io::SeekFrom::Start(0));
}

/// The on-disk file is never longer than the written record count: a fresh
/// cold open pre-grows nothing on disk, and appends do not extend the file
/// until a flush writes the records.
#[test]
fn headroom_lives_in_the_buffer_only() {
    let dir = test_dir("headroom");
    let hs = chain(2);

    {
        let mut dat = HeadersDat::open(&dir, 7, 1_024).expect("open with headroom");
        assert_eq!(
            fs::metadata(dir.join("headers.dat"))
                .expect("metadata")
                .len(),
            0,
            "a fresh file must not be pre-grown on disk"
        );
        let h0 = dat.append(&hs[0]).expect("append 1");
        let h1 = dat.append(&hs[1]).expect("append 2");
        assert_eq!((h0, h1), (7, 8));
        assert_eq!(
            fs::metadata(dir.join("headers.dat"))
                .expect("metadata")
                .len(),
            0,
            "appends must not extend the file ahead of the data"
        );
        dat.flush().expect("flush");
        assert_eq!(
            fs::metadata(dir.join("headers.dat"))
                .expect("metadata")
                .len(),
            2 * 80,
            "the flush writes exactly the records"
        );
        drop(dat);
    }

    let dat = HeadersDat::open(&dir, 7, 0).expect("reopen");
    assert_eq!(dat.len(), 2, "both records survive the reopen");
}

/// n real records plus m zero records on disk (an older build's pre-grown
/// headroom) → the reopen counts only the n real ones and the file is
/// n × 80 bytes afterwards.
#[test]
fn real_records_plus_zero_tail_reopen_counts_only_real() {
    let dir = test_dir("real-plus-zeros");
    let hs = chain(5);
    {
        let mut store = Store::open_cold(&dir, 0).expect("cold open");
        for h in &hs {
            store.append(h).expect("append");
        }
        store.close().expect("close");
    }
    let path = dir.join("headers.dat");
    assert_eq!(
        fs::metadata(&path).expect("metadata").len(),
        5 * 80,
        "5 full records"
    );
    zero_out(&path, 8); // 5 real + 3 zero records (the old-build shape)

    let mut store = Store::open(&dir).expect("reopen");
    assert_eq!(store.dat.len(), 5, "zero records are not counted");
    assert_eq!(
        fs::metadata(&path).expect("metadata").len(),
        5 * 80,
        "file truncated to what survived"
    );
    assert_eq!(store.dat.tip_height(), Some(4));
    store.check_links().expect("check_links on survivors");
    store.close().expect("close");
}

/// The real stuck store's shape: an all-zero `headers.dat` (14,831 records
/// via `set_len` on a fresh file). The cold open repairs it to empty, and
/// the cold start then appends from the base as usual.
#[test]
fn all_zero_file_reopens_empty_then_cold_start_appends() {
    let dir = test_dir("all-zero");
    zero_out(&dir.join("headers.dat"), 14_831);

    let hs = chain(4);
    let mut store = Store::open_cold(&dir, 1_459_940).expect("cold open on the zero file");
    assert!(store.dat.is_empty(), "an all-zero file opens empty");
    assert_eq!(
        fs::metadata(dir.join("headers.dat"))
            .expect("metadata")
            .len(),
        0,
        "the zero file is truncated to nothing"
    );
    for (expected, h) in (1_459_940u64..).zip(hs.iter()) {
        assert_eq!(store.append(h).expect("cold-start append"), expected);
    }
    assert_eq!(store.dat.tip_height(), Some(1_459_943));
    store.close().expect("close");

    let mut s2 = Store::open(&dir).expect("reopen");
    assert_eq!(s2.dat.len(), 4, "the cold start's records persist");
    assert_eq!(
        fs::metadata(dir.join("headers.dat"))
            .expect("metadata")
            .len(),
        4 * 80
    );
    s2.check_links().expect("check_links");
    s2.close().expect("close 2");
}

/// A simulated kill: open with headroom, append, drop without `flush`.
/// Reopening never counts a zero record — neither in the new build (the
/// file simply never grew) nor in the old build's torn-flush shape (the
/// pre-grown zero tail is repaired away at open).
#[test]
fn killed_before_flush_never_counts_zero_records() {
    let hs = chain(3);

    // (a) New build: the file is still empty when the process dies.
    let dir = test_dir("kill-new");
    {
        let mut store = Store::open_cold(&dir, 0).expect("cold open");
        for h in &hs {
            store.append(h).expect("append");
        }
        // No close: a SIGKILL leaves the dirty buffer unwritten.
        drop(store);
    }
    let store = Store::open(&dir).expect("reopen after kill");
    assert!(
        store.dat.is_empty(),
        "unflushed appends are lost, zeros are not counted"
    );
    assert_eq!(
        fs::metadata(dir.join("headers.dat"))
            .expect("metadata")
            .len(),
        0
    );
    drop(store);

    // (b) Old build's shape: the file was pre-grown with zeros before the
    // process died, so the disk holds a zero tail.
    let dir = test_dir("kill-old-shape");
    {
        let mut store = Store::open_cold(&dir, 0).expect("cold open");
        for h in &hs {
            store.append(h).expect("append");
        }
        drop(store);
    }
    zero_out(&dir.join("headers.dat"), 1_024); // the old open's pre-grown tail
    let mut store = Store::open(&dir).expect("reopen old-shape file");
    assert!(store.dat.is_empty(), "the zero tail is dropped at open");
    assert_eq!(
        fs::metadata(dir.join("headers.dat"))
            .expect("metadata")
            .len(),
        0
    );
    // The store is usable again: the cold start appends from the base.
    for h in &hs {
        store.append(h).expect("re-append");
    }
    assert_eq!(store.dat.tip_height(), Some(2));
    store.close().expect("close");
    let mut s2 = Store::open(&dir).expect("final reopen");
    assert_eq!(s2.dat.len(), 3, "the re-appended records persist");
    s2.check_links().expect("check_links");
    s2.close().expect("close 2");
}

/// A corrupted link byte mid-file is a torn tail (P6-H1 decision):
/// everything at or above the break is dropped and the file truncates to
/// the last consistent prefix — the store reopens clean, `check_links`
/// passes on the survivors, and the next append re-links from the kept
/// tip (the driver's re-fetch self-heals the store). The pre-fix
/// behaviour — a hard `BrokenLink` on reopen that nothing could recover —
/// is gone by design.
#[test]
fn mid_file_corrupt_record_is_repaired_not_fatal() {
    let dir = test_dir("mid-file-corrupt");
    let hs = chain(4);
    {
        let mut store = Store::open_cold(&dir, 0).expect("cold open");
        for h in &hs {
            store.append(h).expect("append");
        }
        store.close().expect("close");
    }
    let path = dir.join("headers.dat");
    let mut buf = fs::read(&path).expect("read");
    let off = 2 * 80 + 4 + 7; // one byte inside record 2's prev_block
    buf[off] ^= 0x5A;
    fs::write(&path, buf).expect("write corrupted");

    let mut store = Store::open(&dir).expect("reopen corrupted");
    assert_eq!(store.dat.len(), 2, "records at/above the break are dropped");
    assert_eq!(store.dat.tip_height(), Some(1));
    assert_eq!(
        fs::metadata(&path).expect("metadata").len(),
        2 * 80,
        "file truncates to the survivors"
    );
    store.check_links().expect("surviving prefix is consistent");
    // Resync from the kept tip: the good header re-links.
    assert_eq!(store.append(&hs[2]).expect("re-append after repair"), 2);
    store.close().expect("close 2");

    let mut s2 = Store::open(&dir).expect("final reopen");
    assert_eq!(s2.dat.len(), 3, "the re-fetched record is stored");
    s2.check_links().expect("check_links after resync");
    s2.close().expect("close 3");
}
