//! P3-W1 wire audit — vectors: every captured payload in
//! `test-vectors/wire/{regtest,mainnet}/` decodes under the command it
//! arrived with, known field values are asserted, and payloads re-encode
//! byte-identically where we encode that command.
//!
//! This is the "real bytes" half of the audit: the corpus was produced by
//! `wire_capture.rs` from a live regtest cluster and two mainnet 10226
//! peers, so agreement here is with Core, not with our own encoder.
//!
//! Skips (with a message) when the corpus is empty — i.e. `wire_capture`
//! has not been run. G0 bans ignore attributes, so gating is by precondition.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use rl_p2p::InvType;
use rl_p2p::cmd::Command as P2PCommand;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::decode_version;
use rl_primitives::encoding::{Encodable, Encoder};

/// Core truncates reject reasons to MAX_REJECT_MESSAGE_LENGTH.
const MAX_REJECT_REASON: usize = 111;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

/// (source, command, path) for every `<source>/<command>-<n>.hex` file.
fn corpus() -> Vec<(String, String, PathBuf)> {
    let base = repo_root().join("test-vectors/wire");
    let mut out = Vec::new();
    if !base.exists() {
        return out;
    }
    for src in std::fs::read_dir(&base).expect("read wire base") {
        let src = src.expect("dir entry");
        if !src.path().is_dir() {
            continue;
        }
        let source = src.file_name().to_string_lossy().to_string();
        for f in std::fs::read_dir(src.path()).expect("read source dir") {
            let f = f.expect("dir entry");
            let name = f.file_name().to_string_lossy().to_string();
            if !name.ends_with(".hex") {
                continue;
            }
            // <command>-<n>.hex → command
            let stem = name.strip_suffix(".hex").expect("hex");
            let command = stem.rsplit_once('-').map(|(c, _)| c).unwrap_or(stem);
            out.push((source.clone(), command.to_string(), f.path()));
        }
    }
    out.sort();
    out
}

#[test]
fn wire_corpus_decodes_and_roundtrips() {
    let files = corpus();
    // P6-V42 (finding 070 item 5): the corpus is committed and LOCKed, so an
    // empty one is a broken checkout — fail instead of passing unchecked.
    assert!(
        !files.is_empty(),
        "test-vectors/wire is empty — the committed corpus is missing (re-capture with wire_capture: regtest env + RL_WIRE_CAPTURE=1, RL_WIRE_MAINNET=1)"
    );

    let mut regtest_cmds = BTreeSet::new();
    let mut mainnet_cmds = BTreeSet::new();

    // manifest facts the asserts below use
    let regtest_manifest = repo_root().join("test-vectors/wire/regtest/manifest.json");
    let bogus_hash = std::fs::read_to_string(&regtest_manifest)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("bogus_hash").and_then(|b| b.as_str()).map(from_hex))
        .unwrap_or_default();

    // Pre-pass: the nonces our sessions pinged with, per source — recorded
    // in each session's manifest (`ping_nonce` single value from
    // wire_capture, `ping_nonces` list from wire_effect). Our outbound pings
    // are not corpus files (the capture stores inbound node bytes only).
    let mut sent_nonces: BTreeMap<&String, BTreeSet<u64>> = BTreeMap::new();
    for (source, _, _) in &files {
        let src_dir = repo_root().join("test-vectors/wire").join(source);
        if let Ok(rd) = std::fs::read_dir(&src_dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let set = sent_nonces.entry(source).or_default();
                if let Some(h) = v.get("ping_nonce").and_then(|x| x.as_str()) {
                    set.insert(u64::from_str_radix(h, 16).expect("manifest ping_nonce hex"));
                }
                if let Some(list) = v.get("ping_nonces").and_then(|x| x.as_array()) {
                    for h in list.iter().filter_map(|x| x.as_str()) {
                        set.insert(u64::from_str_radix(h, 16).expect("manifest ping_nonces hex"));
                    }
                }
            }
        }
    }

    for (source, cmd, path) in &files {
        if source == "regtest" {
            regtest_cmds.insert(cmd.clone());
        } else {
            mainnet_cmds.insert(cmd.clone());
        }
        let raw = std::fs::read_to_string(path).expect("read corpus file");
        let bytes = from_hex(raw.trim());
        let pcmd = P2PCommand::new(cmd.as_str()).expect("command name");

        match cmd.as_str() {
            "version" => {
                // The peer's full version: protocol head, 26-byte self-address,
                // sub_version, height, relay, nonce, 32-byte mnAuthChallenge,
                // smartnode bool. decode_version validates the whole chain.
                let info = decode_version(&bytes).expect("decode_version");
                assert!(info.nonce.is_some(), "{source} version lacks nonce");
                assert!(
                    info.sub_version.is_some(),
                    "{source} version lacks sub_version"
                );
                assert!(
                    info.version >= 70_000,
                    "{source} implausible protocol version {}",
                    info.version
                );
                if source == "mainnet" {
                    assert_eq!(info.version, 70_220, "mainnet protocol version");
                }
                // mnAuthChallenge present ⇒ payload tail = varstr subVersion +
                // startingHeight + relay + 32 + 1 bytes beyond the nonce head.
                let min_len = 4 + 8 + 8 + 26 + 26 + 8 + 1 + 4 + 1 + 32 + 1;
                assert!(
                    bytes.len() >= min_len,
                    "{source} version too short: {} < {min_len}",
                    bytes.len()
                );
            }
            "verack" => {
                assert!(bytes.is_empty(), "verack must be empty");
            }
            "ping" => {
                assert_eq!(bytes.len(), 8, "ping must be 8 bytes");
            }
            "pong" => {
                assert_eq!(bytes.len(), 8, "pong must be 8 bytes");
                let n = u64::from_le_bytes(bytes.try_into().expect("pong len"));
                // Every captured pong echoes a nonce WE pinged with (the
                // session's manifest records it); a pong for a
                // node-originated ping would carry a nonce we never sent.
                assert!(
                    sent_nonces
                        .get(source)
                        .map(|s| s.contains(&n))
                        .unwrap_or(false),
                    "pong nonce {n:#x} matches no sent nonce in the {source} corpus"
                );
            }
            "addr" => {
                let Payload::Addr(addrs) = Payload::decode(&pcmd, &bytes).expect("addr decode")
                else {
                    panic!("addr decoded to non-Addr");
                };
                // 30-byte CAddress form (nTime u32 — protocol >= CADDR_TIME_VERSION)
                assert_eq!(
                    addrs.len() * 30 + 1,
                    bytes.len(),
                    "addr entries not 30-byte form"
                );
                if source == "regtest" {
                    assert!(!addrs.is_empty(), "empty addr reply");
                }
            }
            "inv" | "notfound" => {
                let list = match Payload::decode(&pcmd, &bytes).expect("decode") {
                    Payload::Inv(i) | Payload::Notfound(i) => i,
                    other => panic!("decoded to {other:?}"),
                };
                assert!(!list.is_empty(), "empty {cmd}");
                for inv in &list {
                    // Core relays quorum finality as inv items: CLSIG=29, ISLOCK=30,
                    // ISDLOCK=31 (plus Tx/Block) — every type we model is acceptable;
                    // Undefined(0)/Unknown would mean an unmodelled wire value (see
                    // WIRE-AUDIT.md, islock row).
                    assert!(
                        !matches!(inv.inv_type, InvType::Undefined | InvType::Unknown(_)),
                        "unmodelled inv type {:?} in {source} {cmd}",
                        inv.inv_type
                    );
                }
                if cmd == "notfound" && source == "regtest" {
                    assert!(
                        !bogus_hash.is_empty()
                            && list
                                .iter()
                                .any(|i| i.hash.as_bytes() == bogus_hash.as_slice()),
                        "notfound lacks the requested unknown hash"
                    );
                }
            }
            "reject" => {
                let Payload::Reject(r) = Payload::decode(&pcmd, &bytes).expect("reject decode")
                else {
                    panic!("reject decoded to non-Reject");
                };
                assert!(!r.message.is_empty(), "reject without command");
                assert!(
                    r.reason.len() <= MAX_REJECT_REASON,
                    "reject reason {} bytes > {MAX_REJECT_REASON} (Core truncates)",
                    r.reason.len()
                );
                // Core reader (net_processing.cpp:2336): the 32-byte hash is
                // read exactly when strMsg is "tx" or "block".
                assert_eq!(
                    r.hash.is_some(),
                    matches!(r.message.as_str(), "tx" | "block"),
                    "{source} reject {:?} hash presence disagrees with Core",
                    r.message
                );
                // Re-encode byte-identical: the old i32-code / 5-field codecs
                // both consumed these bytes wrong.
                let mut e = Encoder::new();
                r.encode(&mut e).expect("reject re-encode");
                assert_eq!(e.finish(), bytes, "reject re-encode not byte-identical");
            }
            "headers" => {
                let Payload::Headers(hs) = Payload::decode(&pcmd, &bytes).expect("headers decode")
                else {
                    panic!("headers decoded to non-Headers");
                };
                assert!(!hs.is_empty(), "empty headers batch");
                // each entry = 80-byte header + 1-byte nTx trailer (0)
                assert_eq!(
                    bytes.len(),
                    1 + hs.len() * 81,
                    "headers batch size {len} != 1 + {n}x81",
                    len = bytes.len(),
                    n = hs.len()
                );
            }
            "tx" => {
                let Payload::Tx(tx) = Payload::decode(&pcmd, &bytes).expect("tx decode") else {
                    panic!("tx decoded to non-Tx");
                };
                assert!(!tx.outputs.is_empty(), "tx without outputs");
            }
            "merkleblock" | "mnlistdiff" | "spork" | "clsig" | "islock" | "isdlock" => {
                let payload = Payload::decode(&pcmd, &bytes).expect("decode");
                // mainnet may carry legacy forms (e.g. pre-instant-send-1 islock
                // without the height field) that our current codec decodes but
                // would not re-encode identically — note, don't gate.
                let soft = source == "mainnet" && matches!(cmd.as_str(), "islock" | "isdlock");
                if soft {
                    let mut e = Encoder::new();
                    payload.encode(&mut e).expect("re-encode");
                    let out = e.finish();
                    if out != bytes {
                        println!(
                            "note: mainnet {cmd} decode ok, re-encode differs (legacy form? {} vs {} bytes)",
                            out.len(),
                            bytes.len()
                        );
                    }
                    continue; // legacy forms: decode-verified only, no byte gate
                }
                let mut e = Encoder::new();
                payload.encode(&mut e).expect("re-encode");
                assert_eq!(
                    e.finish(),
                    bytes,
                    "{cmd} ({source}) re-encode not byte-identical"
                );
            }
            _ => {
                // Commands we only receive (sendcmpct, senddsq, mnauth, …):
                // they must at least decode to Unknown without erroring.
                let payload = Payload::decode(&pcmd, &bytes).expect("decode unknown");
                match payload {
                    Payload::Unknown { raw } => assert_eq!(raw, bytes, "unknown raw must match"),
                    other => {
                        // we DO encode it — require byte-identical round trip
                        let mut e = Encoder::new();
                        other.encode(&mut e).expect("re-encode");
                        assert_eq!(
                            e.finish(),
                            bytes,
                            "{cmd} ({source}) re-encode not byte-identical"
                        );
                    }
                }
            }
        }
    }

    // full coverage of the card's required inbound set (regtest part).
    // addr/tx are relay commands and under the mocked clock their inv relay
    // is trickle-gated (net_processing.cpp:4523-4525): they are required only
    // when the manifest says they were elicited. clsig/islock depend on quorum
    // lock timing; the capture waits softly for them, so absence is recorded
    // in WIRE-AUDIT.md rather than gated here.
    if regtest_cmds.contains("version") {
        let always = [
            "version",
            "verack",
            "ping",
            "pong",
            "inv",
            "headers",
            "notfound",
            "reject",
            "merkleblock",
            "mnlistdiff",
            "spork",
        ];
        for r in always {
            assert!(
                regtest_cmds.contains(r),
                "regtest corpus missing required command {r:?} (have {:?})",
                regtest_cmds.iter().collect::<Vec<_>>()
            );
        }
        let manifest: Option<serde_json::Value> = std::fs::read_to_string(&regtest_manifest)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let flag = |k: &str| -> bool {
            manifest
                .as_ref()
                .and_then(|v| v.get(k))
                .and_then(|b| b.as_bool())
                .unwrap_or(false)
        };
        if flag("addr_elicited") {
            assert!(
                regtest_cmds.contains("addr"),
                "manifest claims addr elicited but no addr file"
            );
        }
        if flag("tx_frame_received") {
            assert!(
                regtest_cmds.contains("tx"),
                "manifest claims a tx frame but no tx file"
            );
        }
    }
    if !mainnet_cmds.is_empty() {
        for r in ["version", "headers", "spork"] {
            assert!(mainnet_cmds.contains(r), "mainnet corpus missing {r:?}");
        }
    }
    println!(
        "corpus ok: {} files (regtest {:?}, mainnet {:?})",
        files.len(),
        regtest_cmds.iter().collect::<Vec<_>>(),
        mainnet_cmds.iter().collect::<Vec<_>>()
    );
}

/// Hex of a captured corpus file, for spot checks in the audit table.
#[doc(hidden)]
pub fn corpus_hex(path: &std::path::Path) -> String {
    to_hex(&from_hex(
        std::fs::read_to_string(path).expect("read").trim(),
    ))
}
