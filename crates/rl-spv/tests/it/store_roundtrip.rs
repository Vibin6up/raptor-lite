//! Vector-driven `headers.dat` roundtrip: every file in `test-vectors/headers/`
//! is decoded from raw bytes, stored, flushed, reopened, and re-read
//! **byte-identical** (the card's oracle). Store-level failure paths are
//! checked as typed errors: cold open in a fresh directory (disposable-cache
//! guarantee, PLAN §4.3 — deleting `chain/` must always be safe), a
//! never-initialised directory, a truncated record, and a corrupted link byte.

use std::fs;
use std::path::{Path, PathBuf};

use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_spv::store::{Store, StoreError, U256, checkpoints};

const VECTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/headers");

const FILES: [&str; 8] = [
    "genesis_2100",
    "recent_2100",
    "recent_window",
    "checkpoint_0005145",
    "checkpoint_0035000",
    "checkpoint_0061900",
    "checkpoint_0394273",
    "checkpoint_1352257",
];

struct V {
    height: u64,
    hash: String,
    bits: u32,
    time: u32,
    raw: [u8; 80],
}

fn load_file(name: &str) -> Result<Vec<V>, String> {
    let path = Path::new(VECTORS).join(format!("{name}.json"));
    let text = fs::read_to_string(&path).map_err(|e| format!("read {path:?}: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("parse {path:?}: {e}"))?;
    let hs = v["headers"]
        .as_array()
        .ok_or_else(|| "headers array".to_string())?;
    hs.iter()
        .map(|e| {
            let hex = e["header"]
                .as_str()
                .ok_or_else(|| "header hex".to_string())?;
            let mut raw = [0u8; 80];
            for i in 0..80 {
                raw[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                    .map_err(|err| format!("hex byte @{}: {err}", e["height"]))?;
            }
            Ok(V {
                height: e["height"].as_u64().ok_or_else(|| "height".to_string())?,
                hash: e["hash"]
                    .as_str()
                    .ok_or_else(|| "hash".to_string())?
                    .to_string(),
                bits: u32::from_str_radix(
                    e["bits"]
                        .as_str()
                        .ok_or_else(|| "bits".to_string())?
                        .trim_start_matches("0x"),
                    16,
                )
                .map_err(|err| format!("bits @{}: {err}", e["height"]))?,
                time: e["timestamp"]
                    .as_u64()
                    .ok_or_else(|| "timestamp".to_string())? as u32,
                raw,
            })
        })
        .collect()
}

fn test_dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/p2a2-tests")
        .join(name);
    let _ = fs::remove_dir_all(&d);
    d
}

fn decode(v: &V) -> BlockHeader {
    BlockHeader::decode(&mut Decoder::new(&v.raw))
        .unwrap_or_else(|e| panic!("decode @{}: {e}", v.height))
}

/// Decode a recorded display-hash string into a hash whose stored bytes
/// are the byte reversal of the string (internal/wire order, P2-BO-2).
fn hash_of_record(s: &str) -> Result<BlockHash, String> {
    BlockHash::from_display_hex(s).map_err(|e| e.to_string())
}

fn encode(h: &BlockHeader) -> Result<Vec<u8>, rl_primitives::encoding::EncodeError> {
    let mut e = Encoder::new();
    h.encode(&mut e)?;
    Ok(e.finish())
}

/// All 8 vector files: raw → store in `headers.dat` → reopen → byte-identical.
#[test]
fn all_vector_files_roundtrip_byte_identical() {
    for name in FILES {
        let hs = load_file(name).expect("load vectors");
        let base = hs[0].height;
        let dir = test_dir(&format!("roundtrip-{name}"));

        let mut store =
            Store::open_cold(&dir, base).unwrap_or_else(|e| panic!("{name}: cold open: {e}"));
        for vh in &hs {
            let hdr = decode(vh);
            assert_eq!(
                hdr.hash(),
                hash_of_record(&vh.hash).expect("recorded hash"),
                "{name}: recorded hash mismatch @{}",
                vh.height
            );
            let h = store
                .append(&hdr)
                .unwrap_or_else(|e| panic!("{name}: append @{}: {e}", vh.height));
            assert_eq!(h, vh.height, "{name}: returned height");
        }
        store.close().expect("close after append");
        drop(store);

        let mut s2 = Store::open(&dir).unwrap_or_else(|e| panic!("{name}: reopen: {e}"));
        for vh in &hs {
            let got = s2
                .read_header(vh.height)
                .unwrap_or_else(|| panic!("{name}: missing @{}", vh.height));
            assert_eq!(
                encode(&got).expect("encode").as_slice(),
                &vh.raw,
                "{name}: not byte-identical @{}",
                vh.height
            );
            assert_eq!(
                got.hash(),
                hash_of_record(&vh.hash).expect("recorded hash"),
                "{name}: hash after reload @{}",
                vh.height
            );
        }
        s2.check_links()
            .unwrap_or_else(|e| panic!("{name}: check_links: {e}"));
        s2.close().expect("close at end");
    }
}

/// The five checkpoint vector files agree with the embedded constants
/// (height / nBits / time / hash) that `Store` persists on cold open.
#[test]
fn checkpoint_files_match_embedded_constants() {
    let pairs = [
        (&checkpoints::MAINNET[0], "checkpoint_0005145"),
        (&checkpoints::MAINNET[1], "checkpoint_0035000"),
        (&checkpoints::MAINNET[2], "checkpoint_0061900"),
        (&checkpoints::MAINNET[3], "checkpoint_0394273"),
        (&checkpoints::MAINNET[4], "checkpoint_1352257"),
    ];
    for (cp, name) in pairs {
        let hs = load_file(name).expect("load vectors");
        let entry = hs
            .iter()
            .find(|v| v.height == cp.height)
            .unwrap_or_else(|| panic!("{name}: height {} not in file", cp.height));
        assert_eq!(entry.bits, cp.nbits, "{name}: nBits");
        assert_eq!(entry.time, cp.time, "{name}: time");
        assert_eq!(entry.hash, cp.hash.to_string(), "{name}: hash");
        assert_eq!(decode(entry).hash(), cp.hash, "{name}: decoded");
    }
}

/// PLAN §4.3: the chain directory is a disposable cache. Fresh dir → cold
/// open succeeds and is re-openable; reading the store back gives back the
/// persisted (mainnet) checkpoint table.
#[test]
fn fresh_directory_cold_open_is_safe() {
    let dir = test_dir("cold-open");
    let mut store = Store::open_cold(&dir, 0).expect("cold open");
    assert_eq!(store.checkpoint_table().len(), 5, "mainnet table");
    for h in [5145u64, 35000, 61900, 394273, 1352257] {
        assert!(store.checkpoint_table().get(h).is_some(), "missing {h}");
    }
    assert!(store.read_header(0).is_none(), "nothing stored yet");
    store.close().expect("close");

    let mut s2 = Store::open(&dir).expect("reopen warm");
    assert_eq!(s2.checkpoint_table().len(), 5);
    s2.close().expect("close 2");
}

/// A directory that was never initialised fails with a typed error —
/// never a panic.
#[test]
fn never_initialized_dir_gives_typed_error() {
    let dir = test_dir("never-init");
    let err = Store::open(&dir).expect_err("no store there");
    assert!(
        matches!(err, StoreError::MissingStore { .. }),
        "expected MissingStore, got {err:?}"
    );
}

/// Truncating `headers.dat` mid-record yields a typed `TruncatedRecord`
/// error on reopen (a sync crash must not take the process down).
#[test]
fn truncated_record_is_typed_error() {
    let hs = load_file("genesis_2100").expect("load vectors");
    let dir = test_dir("truncated");
    let mut store = Store::open_cold(&dir, 0).expect("cold open");
    for vh in hs.iter().take(5) {
        store.append(&decode(vh)).expect("append");
    }
    store.close().expect("close");

    let path = dir.join("headers.dat");
    let len = fs::metadata(&path).expect("metadata").len();
    assert_eq!(len, 5u64 * 80, "5 full records");
    {
        use std::io::Seek;
        use std::io::SeekFrom;
        // Read-write open: `set_len` needs write access on the fd.
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for truncate");
        f.set_len(len - 13).expect("truncate");
        f.seek(SeekFrom::Start(0)).expect("seek");
        drop(f);
    }
    let err = Store::open(&dir).expect_err("reopen truncated");
    match &err {
        StoreError::TruncatedRecord { file_len, rem } => {
            assert_eq!(*file_len, len - 13);
            assert_eq!(*rem, 67);
        }
        other => panic!("expected TruncatedRecord, got {other:?}"),
    }
}

/// A single corrupted byte inside a record's `prev_block` field is
/// repaired on reopen (P6-H1): the record at the break is dropped with
/// everything above it, the file truncates to the last consistent prefix,
/// and the store reopens clean — `check_links` passes on the survivors and
/// the next append re-links from the kept tip. The pre-fix behaviour (a
/// hard `BrokenLink` on reopen that nothing could recover) is gone by
/// design: a tail the walk cannot validate is torn garbage, and the driver
/// re-fetches it.
#[test]
fn corrupted_link_byte_repaired_on_reopen() {
    let hs = load_file("genesis_2100").expect("load vectors");
    let dir = test_dir("corrupt-link");
    let mut store = Store::open_cold(&dir, 0).expect("cold open");
    for vh in hs.iter().take(3) {
        store.append(&decode(vh)).expect("append");
    }
    store.close().expect("close");

    // Control: the uncorrupted store passes.
    {
        let mut c = Store::open(&dir).expect("open control");
        assert_eq!(c.dat.len(), 3);
        c.check_links().expect("control check_links");
        c.close().expect("close control");
    }

    // Corrupt one byte of record 2's prev_block field (bytes 4..36).
    let path = dir.join("headers.dat");
    let mut buf = fs::read(&path).expect("read");
    let off = 2 * 80 + 4 + 7;
    buf[off] ^= 0x5A;
    fs::write(&path, buf).expect("write corrupted");

    let mut s2 = Store::open(&dir).expect("reopen corrupted");
    assert_eq!(s2.dat.len(), 2, "the corrupt record is dropped");
    assert_eq!(s2.dat.tip_height(), Some(1));
    assert_eq!(
        fs::metadata(&path).expect("metadata").len(),
        2 * 80,
        "file truncates to the survivors"
    );
    s2.check_links().expect("surviving prefix is consistent");
    // Resync from the kept tip: the good header re-links.
    assert_eq!(
        s2.append(&decode(&hs[2])).expect("re-append after repair"),
        2
    );
    s2.close().expect("close 2");

    let mut s3 = Store::open(&dir).expect("final reopen");
    assert_eq!(s3.dat.len(), 3, "the re-fetched record is stored");
    s3.check_links().expect("check_links after resync");
    s3.close().expect("close 3");
}

/// End-to-end: build `HeaderChain` from the whole `genesis_2100` file.
/// Linkage must hold against the seeded genesis + checkpoint anchors, and
/// the accumulated chainwork must hit the live-node oracle value at 2101.
#[test]
fn build_chain_from_vectors_reaches_node_oracle() {
    let hs = load_file("genesis_2100").expect("load vectors");
    let dir = test_dir("build-chain");
    let mut store = Store::open_cold(&dir, 0).expect("cold open");
    for vh in &hs {
        store.append(&decode(vh)).expect("append");
    }
    let chain = store.build_chain().expect("build_chain");
    let tip = hs.last().unwrap();
    let tip_hash = hash_of_record(&tip.hash).expect("tip hash");
    assert_eq!(chain.best_hash(), Some(tip_hash), "best tip");
    let node = chain.node(tip_hash).expect("tip node");
    assert_eq!(node.height, Some(2101));
    // Live-node oracle (develop@458a069 node, chainwork at height 2101).
    assert_eq!(
        node.work,
        Some(U256::from(0x000c_0219_db05u64)),
        "chainwork @2101"
    );
    chain.verify(tip_hash).expect("verify tip");
    store.close().expect("close");
}
