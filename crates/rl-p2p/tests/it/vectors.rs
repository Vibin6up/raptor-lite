//! Oracle round-trips against the captured test vectors:
//! `decode(raw) -> encode() == raw`, byte-identical, for every clsig,
//! mnlistdiff, spork and isdlock capture in `test-vectors/`.
//!
//! Fixtures are machine-generated JSON with a stable schema; the small
//! extractors below read them without adding a serde dependency (which the
//! dep allowlist does not carry for this crate).

use std::fs;

use rl_p2p::{Clsig, Command, FinalCommitment, InvType, MnListDiff, Payload, SmlEntry, Spork};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};

const VEC_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors");

// ---------- tiny JSON extractors (stable machine-generated schema) ----------

/// Positions of every `"<key>"` occurrence in the document, in order.
fn find_all(s: &str, key: &str) -> Vec<usize> {
    let needle = format!("\"{key}\"");
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(i) = s[start..].find(&needle) {
        let pos = start + i;
        out.push(pos);
        start = pos + needle.len();
    }
    out
}

/// String value following the key at `pos`.
fn string_value(s: &str, pos: usize) -> Option<String> {
    let after = pos + 1;
    let colon = s[after..].find(':')? + after;
    let t = s[colon + 1..].trim_start();
    let t = t.strip_prefix('"')?;
    let mut out = String::new();
    let chars = t.chars();
    let mut escaped = false;
    for c in chars {
        if escaped {
            out.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' => break,
            _ => out.push(c),
        }
    }
    Some(out)
}

/// Integer value following the key at `pos`.
fn number_value(s: &str, pos: usize) -> Option<i64> {
    let after = pos + 1;
    let colon = s[after..].find(':')? + after;
    let t = s[colon + 1..].trim_start();
    let end = t
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+')))
        .unwrap_or(t.len());
    t[..end].parse().ok()
}

fn hex_of(s: &str, key: &str, nth: usize) -> Vec<u8> {
    let pos = find_all(s, key)[nth];
    let Some(v) = string_value(s, pos) else {
        panic!("{key} #{nth}: missing string value");
    };
    hex(&v)
}

fn hex(b: &str) -> Vec<u8> {
    assert!(b.len().is_multiple_of(2), "odd-length hex: {b}");
    (0..b.len() / 2)
        .map(|i| {
            let pair = &b[2 * i..2 * i + 2];
            match u8::from_str_radix(pair, 16) {
                Ok(v) => v,
                Err(e) => panic!("hex digit {pair}: {e}"),
            }
        })
        .collect()
}

/// 32-byte *display* hex (reversed, Core-RPC style) -> stored byte order.
fn rev_hex(h: &str) -> Vec<u8> {
    hex(h).into_iter().rev().collect()
}

/// Append a compact-size (Core varint) count: `<0xFD` one byte, else
/// `0xFD`+u16 / `0xFE`+u32 little-endian.
fn push_cs(out: &mut Vec<u8>, n: usize) {
    if n < 0xFD {
        out.push(n as u8);
    } else if n <= 0xFFFF {
        out.push(0xFD);
        out.extend_from_slice(&(n as u16).to_le_bytes());
    } else {
        out.push(0xFE);
        out.extend_from_slice(&(n as u32).to_le_bytes());
    }
}

/// Hex string array values following `"key": [ ... ]`.
fn array_values(json: &str, key: &str) -> Vec<String> {
    let pos = find_all(json, key)[0];
    let after = pos + 1;
    let Some(lb) = json[after..].find('[').map(|i| i + after) else {
        panic!("{key}: array open not found");
    };
    let Some(rb) = json[lb + 1..].find(']').map(|i| i + lb + 1) else {
        panic!("{key}: array close not found");
    };
    json[lb + 1..rb]
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_matches('"').to_string())
        .collect()
}

/// Reconstruct the wire payload for captures that store no
/// `raw_payload_hex`, from their parts. Layout: Core
/// `CSimplifiedMNListDiff` (`evo/simplifiedmns.h`), spec 08:
/// baseBlockHash | blockHash | PMT (nTransactions | cs hashes | bitmap)
/// | cbTx | deletedMNs | mnList | deletedQuorums | newQuorums.
fn rebuild_mnlistdiff(json: &str) -> Vec<u8> {
    let mut out = Vec::new();
    // baseBlockHash | blockHash (display hex -> stored order).
    let Some(base) = string_value(json, find_all(json, "base_block_hash")[0]) else {
        panic!("base_block_hash: missing string value");
    };
    out.extend(rev_hex(&base));
    let Some(bh) = string_value(json, find_all(json, "block_hash")[0]) else {
        panic!("block_hash: missing string value");
    };
    out.extend(rev_hex(&bh));
    // PMT.
    let Some(total_v) = number_value(json, find_all(json, "total_transactions")[0]) else {
        panic!("total_transactions: missing number");
    };
    let total = total_v as u32;
    out.extend_from_slice(&total.to_le_bytes());
    let hashes = array_values(json, "hashes");
    push_cs(&mut out, hashes.len());
    for h in &hashes {
        out.extend(rev_hex(h));
    }
    // The JSON stores the packed bitmap bytes WITHOUT their compact-size
    // length (the reference parser strips it via `vbytes()`), so the wire
    // form needs the cs length pushed first.
    let bitmap = hex_of(json, "bitmap", 0);
    push_cs(&mut out, bitmap.len());
    out.extend(bitmap);
    out.extend(hex_of(json, "cb_tx_raw_hex", 0));
    // deletedMNs: cs x 32-byte display hashes.
    let dels = array_values(json, "deleted_mns");
    push_cs(&mut out, dels.len());
    for h in &dels {
        out.extend(rev_hex(h));
    }
    // mnList (151-byte SML entries), then deletedQuorums, then newQuorums:
    // every "raw_hex" in the file is either a 151-byte entry or a
    // FinalCommitment; the first `sml_count` are entries.
    let raws: Vec<Vec<u8>> = find_all(json, "raw_hex")
        .iter()
        .map(|pos| {
            let Some(s) = string_value(json, *pos) else {
                panic!("raw_hex: missing string value");
            };
            hex(&s)
        })
        .collect();
    let sml_count = find_all(json, "operator_public_key").len();
    let commitments: Vec<Vec<u8>> = raws.iter().skip(sml_count).cloned().collect();
    push_cs(&mut out, sml_count);
    for e in &raws[..sml_count] {
        out.extend_from_slice(e);
    }
    // deletedQuorums: (llmqType u8, quorumHash 32) pairs.
    let delq: Vec<(u8, String)> = find_all(json, "llmq_type")
        .iter()
        .map(|pos| {
            let Some(t_v) = number_value(json, *pos) else {
                panic!("llmq_type: missing number");
            };
            let hashes = find_all(json, "hash");
            let Some(hp) = hashes.iter().find(|p| **p > *pos) else {
                panic!("quorum hash follows llmq_type");
            };
            let Some(h) = string_value(json, *hp) else {
                panic!("quorum hash: missing string value");
            };
            (t_v as u8, h)
        })
        .collect();
    push_cs(&mut out, delq.len());
    for (t, h) in &delq {
        out.push(*t);
        out.extend(rev_hex(h));
    }
    push_cs(&mut out, commitments.len());
    for c in &commitments {
        out.extend_from_slice(c);
    }
    out
}

// ---------- oracle tests ----------

/// Every captured ChainLock signature round-trips byte-identically.
#[test]
fn clsig_round_trip() {
    let json = fs::read_to_string(format!("{VEC_ROOT}/clsig/chainlocks.json")).unwrap();
    let raws = find_all(&json, "payload_hex");
    let heights = find_all(&json, "height");
    assert!(!raws.is_empty(), "no captures found");
    assert_eq!(raws.len(), heights.len());
    let cmd = Command::new("clsig").unwrap();
    for (i, raw_pos) in raws.iter().enumerate() {
        let raw = hex(&string_value(&json, *raw_pos).unwrap());
        let p =
            Payload::decode(&cmd, &raw).unwrap_or_else(|e| panic!("clsig #{i} decode failed: {e}"));
        match p {
            Payload::Clsig(Clsig {
                height,
                block_hash,
                signature,
            }) => {
                assert_eq!(i64::from(height), number_value(&json, heights[i]).unwrap());
                assert_eq!(signature.as_slice(), &hex_of(&json, "signature", i)[..]);
                let bh = string_value(&json, find_all(&json, "block_hash")[i]).unwrap();
                assert_eq!(block_hash.to_display_hex(), bh);
            }
            other => panic!("clsig #{i}: expected Clsig, got {other:?}"),
        }
        assert_eq!(
            p.to_vec().unwrap(),
            raw,
            "clsig #{i} must round-trip byte-identically"
        );
    }
}

/// Every captured deterministic InstantSend lock round-trips byte-identically.
#[test]
fn isdlock_round_trip() {
    let dir = format!("{VEC_ROOT}/isdlock");
    let mut files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no isdlock captures in {dir}");
    let cmd = Command::new("isdlock").unwrap();
    for name in files {
        let json = fs::read_to_string(format!("{dir}/{name}")).unwrap();
        let raw = hex_of(&json, "raw_payload_hex", 0);
        let p = Payload::decode(&cmd, &raw)
            .unwrap_or_else(|e| panic!("isdlock {name} decode failed: {e}"));
        match p {
            Payload::IsLock(rl_p2p::IsLockPayload::IsdLock(ref l)) => {
                assert_eq!(
                    i64::from(l.version),
                    number_value(&json, find_all(&json, "n_version")[0]).unwrap()
                );
                // One "out_index" per input; the top-level txid is the last
                // "txid" occurrence (the others are inside inputs).
                assert_eq!(
                    l.inputs.len() as i64,
                    find_all(&json, "out_index").len() as i64
                );
                assert_eq!(
                    l.txid.to_display_hex(),
                    string_value(&json, *find_all(&json, "txid").last().unwrap()).unwrap()
                );
                assert_eq!(
                    l.cycle_hash.to_display_hex(),
                    string_value(&json, find_all(&json, "cycle_hash")[0]).unwrap()
                );
                assert_eq!(l.signature.as_slice(), &hex_of(&json, "signature", 0)[..]);
            }
            other => panic!("isdlock {name}: expected IsdLock, got {other:?}"),
        }
        assert_eq!(
            p.to_vec().unwrap(),
            raw,
            "isdlock {name} must round-trip byte-identically"
        );
    }
}

/// Core broadcasts deterministic locks under `islock` too
/// (`net_processing.cpp:1679`), so the `islock` command accepts BOTH wire
/// forms: every captured deterministic lock decodes under `islock` as an
/// `IsdLock`, field-equal to its `isdlock` decode, and re-encodes
/// byte-identically; a synthetic 165-byte legacy lock still decodes as
/// `IsLock`; garbage errors.
#[test]
fn islock_accepts_both_lock_forms() {
    let dir = format!("{VEC_ROOT}/isdlock");
    let mut files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no isdlock captures in {dir}");
    let islock = Command::new("islock").unwrap();
    let isdlock = Command::new("isdlock").unwrap();
    for name in files {
        let json = fs::read_to_string(format!("{dir}/{name}")).unwrap();
        let raw = hex_of(&json, "raw_payload_hex", 0);
        let under_islock = Payload::decode(&islock, &raw)
            .unwrap_or_else(|e| panic!("islock {name} decode failed: {e}"));
        let under_isdlock = Payload::decode(&isdlock, &raw)
            .unwrap_or_else(|e| panic!("isdlock {name} decode failed: {e}"));
        match (&under_islock, &under_isdlock) {
            (
                Payload::IsLock(rl_p2p::IsLockPayload::IsdLock(a)),
                Payload::IsLock(rl_p2p::IsLockPayload::IsdLock(b)),
            ) => {
                assert_eq!(a, b, "islock {name}: field-equal to its isdlock decode");
            }
            (l, d) => panic!("islock {name}: expected both decodes as IsdLock, got {l:?} / {d:?}"),
        }
        assert_eq!(
            under_islock.to_vec().unwrap(),
            raw,
            "islock {name} must round-trip byte-identically"
        );
    }

    // A synthetic 165-byte legacy lock (count 1: 1 + 36 + 32 + 96) still
    // decodes under `islock` as the legacy form.
    let mut legacy = vec![1u8];
    legacy.extend_from_slice(&[0u8; 36]); // one OutPoint: hash 32 | index 4
    legacy.extend_from_slice(&[0u8; 32]); // txid
    legacy.extend_from_slice(&[0u8; 96]); // signature
    assert_eq!(legacy.len(), 165);
    let p = Payload::decode(&islock, &legacy).unwrap();
    match &p {
        Payload::IsLock(rl_p2p::IsLockPayload::IsLock(l)) => {
            assert_eq!(l.inputs.len(), 1);
        }
        other => panic!("synthetic legacy lock: expected IsLock, got {other:?}"),
    }
    assert_eq!(p.to_vec().unwrap(), legacy, "legacy islock must round-trip");

    // Garbage: neither form consumes it, so the decode errors.
    let garbage = [0xABu8; 165];
    assert!(
        Payload::decode(&islock, &garbage).is_err(),
        "garbage must not decode as either lock form"
    );
}

/// Every captured spork reconstructs through our encoder and decodes back
/// to the captured values (captures store parsed fields, not raw frames).
#[test]
fn spork_reconstruct_and_decode() {
    let json = fs::read_to_string(format!("{VEC_ROOT}/sporks/live_sporks.json")).unwrap();
    let ids = find_all(&json, "spork_id");
    assert!(!ids.is_empty(), "no sporks captured");
    for (i, id_pos) in ids.iter().enumerate() {
        let id = number_value(&json, *id_pos).unwrap() as i32;
        let value = number_value(&json, find_all(&json, "value")[i]).unwrap();
        let time = number_value(&json, find_all(&json, "time_signed")[i]).unwrap();
        let sig = hex_of(&json, "signature", i);
        let spork = Spork {
            spork_id: id,
            value,
            time_signed: time,
            signature: sig.clone(),
        };
        let mut e = Encoder::new();
        spork.encode(&mut e).unwrap();
        let wire = e.finish();
        // The wire length must match the "consumed" byte count the capture
        // recorded (86 for the standard 65-byte signature).
        let consumed = number_value(&json, find_all(&json, "consumed")[i]).unwrap();
        assert_eq!(
            wire.len() as i64,
            consumed,
            "spork {id} wire length vs captured consumed"
        );
        // Rebuild the expected wire bytes by hand: id i32 LE + value i64 LE
        // + time i64 LE + cs sig.
        let mut expected = Vec::new();
        expected.extend_from_slice(&id.to_le_bytes());
        expected.extend_from_slice(&value.to_le_bytes());
        expected.extend_from_slice(&time.to_le_bytes());
        let mut ve = Encoder::new();
        ve.var_bytes(&sig);
        expected.extend_from_slice(&ve.finish());
        assert_eq!(wire, expected, "spork {id} encoding");
        // And the codec decodes its own wire form back to the same values.
        let cmd = Command::new("spork").unwrap();
        let p = Payload::decode(&cmd, &wire).unwrap();
        match p {
            Payload::Spork(s) => {
                assert_eq!(s, spork);
            }
            other => panic!("spork {id}: expected Spork, got {other:?}"),
        }
    }
}

/// Every captured mnlistdiff round-trips byte-identically, including the
/// embedded SML entries and quorum commitments.
#[test]
fn mnlistdiff_round_trip() {
    let dir = format!("{VEC_ROOT}/mnlistdiff");
    let mut files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no mnlistdiff captures in {dir}");
    let cmd = Command::new("mnlistdiff").unwrap();
    for name in files {
        let json = fs::read_to_string(format!("{dir}/{name}")).unwrap();
        // The `*_verification.json` files are offline merkle-root checks,
        // not wire captures; skip them.
        if !json.contains("\"mn_list\"") {
            continue;
        }
        let raw = match find_all(&json, "raw_payload_hex").first() {
            Some(pos) => hex(&string_value(&json, *pos).unwrap()),
            None => rebuild_mnlistdiff(&json),
        };
        let consumed = number_value(&json, find_all(&json, "consumed")[0]).unwrap();
        assert_eq!(
            raw.len() as i64,
            consumed,
            "{name}: payload length vs consumed"
        );
        let p = Payload::decode(&cmd, &raw)
            .unwrap_or_else(|e| panic!("mnlistdiff {name} decode failed: {e}"));
        match p {
            Payload::MnListDiff(MnListDiff { ref mn_list, .. }) => {
                // Sub-layouts: every "raw_hex" in the file is either a 151-byte
                // SML entry or a FinalCommitment; each must round-trip too.
                for pos in find_all(&json, "raw_hex") {
                    let sub = hex(&string_value(&json, pos).unwrap());
                    if sub.len() == 151 {
                        let e = SmlEntry::decode(&mut Decoder::new(&sub)).unwrap();
                        let mut en = Encoder::new();
                        e.encode(&mut en).unwrap();
                        assert_eq!(en.finish(), sub, "{name}: SML entry sub-round-trip");
                    } else {
                        let q = FinalCommitment::decode(&mut Decoder::new(&sub)).unwrap();
                        let mut en = Encoder::new();
                        q.encode(&mut en).unwrap();
                        assert_eq!(
                            en.finish(),
                            sub,
                            "{name}: FinalCommitment sub-round-trip ({} votes)",
                            q.votes.len()
                        );
                    }
                }
                assert_eq!(mn_list.len(), find_all(&json, "operator_public_key").len());
            }
            other => panic!("mnlistdiff {name}: expected MnListDiff, got {other:?}"),
        }
        assert_eq!(
            p.to_vec().unwrap(),
            raw,
            "mnlistdiff {name} must round-trip byte-identically"
        );
    }
}

/// Inv types from the protocol decode/encode at their Core `GetDataMsg`
/// values (spec 10 §3.11: clsig=29, isdlock=31, spork=6, ...).
#[test]
fn inv_types_round_trip() {
    use rl_p2p::Inv;
    // (variant, wire value) pairs straight from Core's GetDataMsg enum.
    let types = [
        (InvType::Tx, 1u32),
        (InvType::Block, 2),
        (InvType::FilteredBlock, 3),
        (InvType::Spork, 6),
        (InvType::from_u32(29), 29), // MSG_CLSIG
        (InvType::from_u32(30), 30), // MSG_ISLOCK (legacy)
        (InvType::IsdLock, 31),
    ];
    let hash = rl_primitives::hash::Hash256::ZERO;
    for (t, wire_val) in types {
        assert_eq!(
            InvType::from_u32(wire_val),
            t,
            "inv type {wire_val} must map back to itself"
        );
        let inv = Inv { inv_type: t, hash };
        let mut e = Encoder::new();
        inv.encode(&mut e).unwrap();
        let wire = e.finish();
        assert_eq!(wire.len(), 36);
        assert_eq!(u32::from_le_bytes(wire[0..4].try_into().unwrap()), wire_val);
        let back = Inv::decode(&mut Decoder::new(&wire)).unwrap();
        assert_eq!(back, inv);
    }
}
