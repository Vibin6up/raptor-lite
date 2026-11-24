//! Fuzz target: `electrum_reply` — the Electrum JSON reply decoders on
//! ARBITRARY bytes (finding 017 item 3): a reply is whatever an untrusted
//! server sends. P6-V40a (finding 041) adds the streaming proof burst:
//! `VerifiedHistory::prove_many` against a scripted loopback server whose
//! every reply line comes from the input.
//!
//! Invariants: every decoder is total — a typed `String` error or a
//! decoded value, never a panic — across the whole JSON surface (null,
//! wrong shapes, deep nesting, huge arrays). `prove_many` never panics,
//! and whatever it returns as proven re-checks: one proven history per
//! input history, each entry a requested mined entry whose raw tx
//! re-hashes to its txid (nothing unproven is ever returned).
#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use rl_electrum::{
    CheckpointAnchor, ElectrumClient, Endpoint, HeldHeaders, HistoryEntry, VerifiedHistory,
    raw_tx_id,
};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fuzz_target!(|data: &[u8]| {
    decoders(data);
    prove_many_scripted(data);
});

/// The reply decoders on the whole input (finding 017 item 3).
fn decoders(data: &[u8]) {
    let v: serde_json::Value = match serde_json::from_slice(data) {
        Ok(v) => v,
        Err(_) => return, // not even JSON: the transport layer rejects it
    };
    let _ = rl_electrum::parse_version_result(&v);
    let _ = rl_electrum::decode_status(&v);
    let _ = rl_electrum::decode_hex_string(&v);
    let _ = rl_electrum::decode_history_result(&v);
    let _ = rl_electrum::decode_listunspent(&v);
    let _ = rl_electrum::decode_merkle_result(&v);
    let _ = rl_electrum::decode_header_proof(&v, 0);
}

/// Heights at or above `BASE` are held (four fake headers); below it the
/// checkpoint-proof path (`blockchain.block.header`) runs.
const BASE: u64 = 4;

struct Held([BlockHeader; 4]);

impl HeldHeaders for Held {
    fn base(&self) -> u64 {
        BASE
    }
    fn tip(&self) -> u64 {
        BASE + 3
    }
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        let i = usize::try_from(height.checked_sub(BASE)?).ok()?;
        self.0.get(i).cloned()
    }
}

fn header(seed: u8) -> BlockHeader {
    BlockHeader {
        version: 1,
        prev_block: Hash256::of(&[seed]),
        merkle_root: Hash256::of(&[seed, 1]),
        time: u32::from(seed),
        bits: 0,
        nonce: 0,
    }
}

/// Input layout: byte 0 is the shape (low 3 bits: 1-8 entries; bit 3:
/// split them into two histories), bytes 1..=8 the entries' heights
/// (`b % 9`, `0xFF` = mempool), the rest the server's reply lines split
/// on `\n`. A line starting with `{` is sent verbatim (it controls the id,
/// an error object, the framing); any other line is sent as the `result`
/// of the request just read: `{"id":<its id>,"result":<line>}`.
fn prove_many_scripted(data: &[u8]) {
    let Some((&shape, rest)) = data.split_first() else {
        return;
    };
    if rest.len() < 8 {
        return;
    }
    let n = usize::from(shape & 7) + 1;
    let (heights, script) = rest.split_at(8);
    let entries: Vec<HistoryEntry> = heights[..n]
        .iter()
        .enumerate()
        .map(|(i, &b)| HistoryEntry {
            tx_hash: Hash256::of(&[i as u8, b]),
            height: if b == 0xFF { -1 } else { i64::from(b % 9) },
        })
        .collect();
    let lines: Vec<Vec<u8>> = script.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    let split = if shape & 8 != 0 { n / 2 } else { n };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(serve(listener, lines));
        let Ok(client) = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", port)).await else {
            return;
        };
        // A safety net only: the server closes when its script runs out,
        // so the client sees EOF instead of waiting.
        let mut client = client.with_read_timeout(Duration::from_millis(500));
        let held = Held([header(0), header(1), header(2), header(3)]);
        let anchor = CheckpointAnchor {
            height: 9,
            root: Hash256::of(b"anchor"),
        };
        let (first, second) = entries.split_at(split);
        let histories: Vec<&[HistoryEntry]> = if split < n {
            vec![first, second]
        } else {
            vec![first]
        };
        if let Ok(vhs) = VerifiedHistory::prove_many(&mut client, &held, &anchor, &histories).await
        {
            assert_eq!(vhs.len(), histories.len(), "one proven history per input");
            for (vh, h) in vhs.iter().zip(&histories) {
                for v in vh.entries() {
                    assert!(
                        h.iter().any(|e| e.tx_hash == v.txid
                            && e.height >= 0
                            && e.height as u64 == v.height),
                        "a proven entry must be a requested mined entry"
                    );
                    assert_eq!(raw_tx_id(&v.raw_tx), v.txid, "proven raw tx re-hashes");
                }
            }
        }
    });
}

/// Answer each request line with the next script line, then close.
async fn serve(listener: TcpListener, lines: Vec<Vec<u8>>) {
    let Ok((stream, _)) = listener.accept().await else {
        return;
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut requests = BufReader::new(read_half).lines();
    for line in lines {
        let Ok(Some(req)) = requests.next_line().await else {
            return;
        };
        let id = serde_json::from_str::<serde_json::Value>(&req)
            .ok()
            .and_then(|v| v.get("id").and_then(serde_json::Value::as_u64))
            .unwrap_or(0);
        let mut out = if line.first() == Some(&b'{') {
            line
        } else {
            let mut o = format!(r#"{{"id":{id},"result":"#).into_bytes();
            o.extend_from_slice(&line);
            o.push(b'}');
            o
        };
        out.push(b'\n');
        if write_half.write_all(&out).await.is_err() {
            return;
        }
    }
    // Script exhausted: dropping both halves closes the socket.
}
