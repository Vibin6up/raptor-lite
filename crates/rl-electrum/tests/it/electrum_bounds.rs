//! Finding 041 bounds (P6-G04): a server — or anyone on the path, since
//! TLS accepts any certificate — must not be able to
//!
//! * overflow `fold_branch` with a 64+-sibling merkle branch (a shift past
//!   `u64`'s width panics in debug);
//! * hold a request open forever by blank lines every < the read timeout
//!   (`read_line` used to restart its bound per line);
//! * send 8 MiB replies for methods that never need them (per-method caps);
//! * list more history than the caps allow (P6-V40a: 10,000 entries per
//!   address, 50,000 per burst), or make a proof burst hold every reply
//!   until the burst ends (P6-V40a: proofs verify as they stream).
//!
//! The suites are scripted-server / offline — none needs the live harness
//! or sets process-wide state, so they live in the one integration binary
//! (P6-E1e). The two memory bounds re-run this binary as a subprocess per
//! probe (as `rl-p2p/tests/alloc_bounds.rs` does), so their measurement
//! sees no other test. Unit tests touch no network.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rl_electrum::{
    CheckpointAnchor, ElectrumClient, ElectrumError, Endpoint, HeldHeaders, HistoryEntry,
    MAX_HISTORY_PER_ADDRESS, MAX_HISTORY_PER_BURST, UnprovenKind, VerifiedHistory, fold_branch,
    verify_tx_merkle,
};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// branch length cap (proof.rs)
// ---------------------------------------------------------------------------

/// A 65-sibling `get_merkle` branch is refused as [`UnprovenKind::BranchTooLong`]
/// before the fold — on `main` the fold overflows `pos >> level` at level 64
/// and panics (debug), so this test both pins the refusal and the non-panic.
#[test]
fn branch_over_the_len_cap_is_refused_before_the_fold() {
    let leaf = Hash256::of(b"leaf");
    let sib = Hash256::of(b"sibling");
    let branch = vec![sib; 65]; // 65 > MAX_BRANCH_LEN (32)
    let root = Hash256::of(b"root");
    let err = verify_tx_merkle(&leaf, 0, &branch, &root)
        .expect_err("a 65-sibling branch must be refused before the fold");
    assert_eq!(
        err.kind,
        UnprovenKind::BranchTooLong,
        "an over-long branch is refused as BranchTooLong, not folded"
    );
}

/// `fold_branch` with 70 siblings (past `u64`'s width) returns a value
/// instead of panicking on the `pos >> level` shift — and does so
/// deterministically. On `main` this panics in debug (shift overflow).
#[test]
fn fold_branch_survives_a_branch_deeper_than_u64() {
    let leaf = Hash256::of(b"leaf");
    let sib = Hash256::of(b"sibling");
    let branch = vec![sib; 70]; // 70 levels: level 64.. overshoots u64
    let out = fold_branch(&leaf, 5, &branch); // must return, not panic
    assert_eq!(
        out,
        fold_branch(&leaf, 5, &branch),
        "the overflow-safe fold is deterministic"
    );
}

// ---------------------------------------------------------------------------
// scripted servers for the client-side bounds
// ---------------------------------------------------------------------------

/// Bind a one-shot TCP server and hand back its address; the caller spawns the
/// behaviour.
async fn bind_local() -> (SocketAddr, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    (listener.local_addr().expect("local addr"), listener)
}

/// Connect a client to `addr` with the given read timeout.
async fn client_to(addr: SocketAddr, read_timeout: Duration) -> ElectrumClient {
    ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(read_timeout)
}

// ---------------------------------------------------------------------------
// blank-line keep-alive (client.rs read_line)
// ---------------------------------------------------------------------------

/// Finding 041: a server that answers with `\n` every 100 ms (a keep-alive)
/// must not restart the client's read bound per line. With a 500 ms read
/// timeout the request ends in `Timeout` within 2 s — on `main` each blank
/// line restarts the timeout and the request hangs (the 10 s wrapper fires).
#[tokio::test]
async fn blank_line_keepalive_cannot_hold_the_request_open() {
    let (addr, listener) = bind_local().await;
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read_half, mut write_half) = tokio::io::split(stream);
        // Drain the request line so the client's write completes; then
        // stream a blank line every 100 ms until the client gives up.
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut req = String::new();
        let _ = tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut req).await;
        loop {
            if write_half.write_all(b"\n").await.is_err() {
                break; // client dropped
            }
            let _ = write_half.flush().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let mut client = client_to(addr, Duration::from_millis(500)).await;
    let started = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        client.server_version().await
    })
    .await
    .expect("a keep-alive must not hold the request open past 10 s");
    let err = res.expect_err("a blank-line server must time the read out, not answer");
    assert!(
        matches!(err, ElectrumError::Timeout),
        "expected Timeout from the single read bound, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the 500 ms bound must end the read, not restart per blank line: {:?}",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------------
// per-method reply caps (client.rs reply_cap)
// ---------------------------------------------------------------------------

/// Finding 041: a 1 MiB `get_merkle` reply line is refused at the method's
/// 64 KiB cap (the over-cap error `ReadEnd::OverCap` maps to), not parsed —
/// on `main` `get_merkle` uses the 8 MiB blanket cap, so the line is read and
/// fails later as a *parse* error, never naming the cap.
#[tokio::test]
async fn get_merkle_reply_over_the_method_cap_is_refused() {
    let (addr, listener) = bind_local().await;
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        // A `result` string long enough that the whole line far exceeds the
        // 64 KiB `get_merkle` cap before its terminating newline.
        let payload = "a".repeat(70_000);
        let line = format!(r#"{{"id":1,"result":"{payload}"}}"#);
        if stream.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        let _ = stream.write_all(b"\n").await;
        let _ = stream.flush().await;
        // Hold the socket open so the client cannot fall back to an EOF.
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let mut client = client_to(addr, Duration::from_secs(10)).await;
    let txid = Hash256::from_display_hex("cd".repeat(32).as_str()).expect("txid");
    let err = client
        .tx_get_merkle(&txid, 0)
        .await
        .expect_err("an over-cap reply must be refused, not parsed");
    match &err {
        ElectrumError::Malformed(msg) => {
            assert!(msg.contains("cap"), "the refusal must name the cap: {msg}")
        }
        other => panic!("expected the over-cap Malformed refusal, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// burst deadline (client.rs request_many)
// ---------------------------------------------------------------------------

/// Finding 041: a `request_many` burst against a server that never answers but
/// streams blank lines ends by its deadline. A short read timeout keeps the
/// test fast; on `main` the blank lines restart the per-read timeout and the
/// burst hangs (the 10 s wrapper fires).
#[tokio::test]
async fn request_many_burst_ends_by_its_deadline_against_blank_lines() {
    let (addr, listener) = bind_local().await;
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (_read_half, mut write_half) = tokio::io::split(stream);
        // Never answer; just stream blank lines so the client's reads see
        // activity. Stop when the client drops the socket.
        loop {
            if write_half.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = write_half.flush().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let mut client = client_to(addr, Duration::from_millis(150)).await;
    let reqs: Vec<(&str, serde_json::Value)> = vec![
        ("blockchain.transaction.get", serde_json::json!([])),
        ("blockchain.transaction.get", serde_json::json!([])),
        ("blockchain.transaction.get", serde_json::json!([])),
    ];
    let started = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        client.request_many(&reqs).await
    })
    .await
    .expect("the burst must end by its deadline, not hang on blank lines");
    let err = res.expect_err("a never-answering burst must fail, not return partial");
    assert!(
        matches!(err, ElectrumError::Timeout),
        "the burst must end in Timeout by its deadline, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the short read timeout must end the burst fast: {:?}",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------------
// history caps (client.rs MAX_HISTORY_PER_ADDRESS / MAX_HISTORY_PER_BURST)
// ---------------------------------------------------------------------------

/// One `get_history` result array of `n` entries in compact JSON (~90 B
/// each), every txid distinct: what a server "listing n entries" sends.
fn history_json(n: usize) -> String {
    let mut s = String::with_capacity(n * 90 + 2);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(s, r#"{{"tx_hash":"{:064x}","height":1}}"#, i + 1);
    }
    s.push(']');
    s
}

/// Serve every request line on one connection with `body` as its
/// `result` (each reply carries that request's id). The body is built
/// before the client connects, so a memory probe's baseline holds it and
/// the server copies nothing per reply.
async fn serve_histories(listener: TcpListener, body: Arc<String>) {
    let Ok((stream, _)) = listener.accept().await else {
        return;
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_u64))
            .unwrap_or(0);
        let head = format!(r#"{{"id":{id},"result":"#);
        if write_half.write_all(head.as_bytes()).await.is_err()
            || write_half.write_all(body.as_bytes()).await.is_err()
            || write_half.write_all(b"}\n").await.is_err()
        {
            break; // the client refused the reply and dropped the socket
        }
    }
}

/// A scripthash per address index (64 hex, distinct).
fn scripthashes(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{i:064x}")).collect()
}

fn assert_too_large(err: &ElectrumError, want_cap: usize) {
    match err {
        ElectrumError::HistoryTooLarge { cap, .. } => {
            assert_eq!(*cap, want_cap, "refused at the wrong cap: {err}")
        }
        other => panic!("expected HistoryTooLarge (cap {want_cap}), got {other:?}"),
    }
}

/// P6-V40a (finding 041): a history of exactly `MAX_HISTORY_PER_ADDRESS`
/// entries is served; one entry more is refused as `HistoryTooLarge` at
/// the per-address cap, on the single call and on the burst. On `main`
/// the 10,001-entry history decodes and is returned (the fast restore
/// then fires a proof burst over every entry).
#[tokio::test]
async fn history_over_the_per_address_cap_is_refused() {
    let sh = scripthashes(1);
    let at_cap = Arc::new(history_json(MAX_HISTORY_PER_ADDRESS));
    let over = Arc::new(history_json(MAX_HISTORY_PER_ADDRESS + 1));

    let (addr, listener) = bind_local().await;
    tokio::spawn(serve_histories(listener, at_cap));
    let mut client = client_to(addr, Duration::from_secs(30)).await;
    let ok = client
        .scripthash_get_history(&sh[0])
        .await
        .expect("a history at the cap is served");
    assert_eq!(ok.len(), MAX_HISTORY_PER_ADDRESS);

    let (addr, listener) = bind_local().await;
    tokio::spawn(serve_histories(listener, over.clone()));
    let mut client = client_to(addr, Duration::from_secs(30)).await;
    let err = client
        .scripthash_get_history(&sh[0])
        .await
        .expect_err("one entry over the per-address cap must be refused");
    assert_too_large(&err, MAX_HISTORY_PER_ADDRESS);

    let (addr, listener) = bind_local().await;
    tokio::spawn(serve_histories(listener, over));
    let mut client = client_to(addr, Duration::from_secs(30)).await;
    let err = client
        .scripthash_get_histories(&[sh[0].as_str()])
        .await
        .expect_err("the burst refuses the same history");
    assert_too_large(&err, MAX_HISTORY_PER_ADDRESS);
}

/// P6-V40a (finding 041): six addresses of 10,000 entries each (60,000,
/// over `MAX_HISTORY_PER_BURST`; five are exactly at it) are refused as one
/// `HistoryTooLarge` at the burst cap. On `main` all 60,000 entries are
/// returned.
#[tokio::test]
async fn history_burst_over_the_burst_cap_is_refused() {
    let (addr, listener) = bind_local().await;
    tokio::spawn(serve_histories(
        listener,
        Arc::new(history_json(MAX_HISTORY_PER_ADDRESS)),
    ));
    let mut client = client_to(addr, Duration::from_secs(30)).await;
    let shs = scripthashes(6);
    let refs: Vec<&str> = shs.iter().map(String::as_str).collect();
    let err = client
        .scripthash_get_histories(&refs)
        .await
        .expect_err("60,000 entries in one burst must be refused");
    assert_too_large(&err, MAX_HISTORY_PER_BURST);
}

/// P6-V40a (finding 041): one address listing 200,000 entries (one ~18 MB
/// line, past the 8 MiB reply cap) is a history too large, typed. On
/// `main` it is the generic over-cap `Malformed`.
#[tokio::test]
async fn history_line_over_the_reply_cap_is_a_history_too_large() {
    let (addr, listener) = bind_local().await;
    tokio::spawn(serve_histories(listener, Arc::new(history_json(200_000))));
    let mut client = client_to(addr, Duration::from_secs(30)).await;
    let sh = scripthashes(1);
    let err = client
        .scripthash_get_histories(&[sh[0].as_str()])
        .await
        .expect_err("a 200,000-entry history must be refused");
    assert_too_large(&err, MAX_HISTORY_PER_ADDRESS);
}

/// A header store that holds nothing: the cap refusal comes before any
/// header lookup or request.
struct NoHeaders;

impl HeldHeaders for NoHeaders {
    fn base(&self) -> u64 {
        0
    }
    fn tip(&self) -> u64 {
        0
    }
    fn header_at(&self, _height: u64) -> Option<BlockHeader> {
        None
    }
}

/// P6-V40a (finding 041): `prove_many` refuses histories over either cap
/// before it sends a single request (a caller that hands it histories from
/// elsewhere is bounded too). On `main` it fires the proof burst; the
/// silent server then times the read out (`Timeout`, not the refusal).
#[tokio::test]
async fn prove_many_over_the_caps_sends_nothing() {
    let anchor = CheckpointAnchor {
        height: 0,
        root: Hash256::of(b"anchor"),
    };
    let entry = |i: usize| HistoryEntry {
        tx_hash: Hash256::of(&i.to_le_bytes()),
        height: 1,
    };
    let one_over: Vec<HistoryEntry> = (0..=MAX_HISTORY_PER_ADDRESS).map(entry).collect();
    let nine_k: Vec<HistoryEntry> = (0..9_000).map(entry).collect();
    let cases: [(Vec<&[HistoryEntry]>, usize); 2] = [
        (vec![one_over.as_slice()], MAX_HISTORY_PER_ADDRESS),
        (vec![nine_k.as_slice(); 6], MAX_HISTORY_PER_BURST), // 54,000
    ];
    for (histories, cap) in cases {
        let (addr, listener) = bind_local().await;
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<usize>();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            // Count request lines until the client hangs up; never answer.
            let mut lines = BufReader::new(stream).lines();
            let mut seen = 0usize;
            while let Ok(Some(_)) = lines.next_line().await {
                seen += 1;
            }
            let _ = seen_tx.send(seen);
        });
        let mut client = client_to(addr, Duration::from_millis(300)).await;
        let err = VerifiedHistory::prove_many(&mut client, &NoHeaders, &anchor, &histories)
            .await
            .expect_err("histories over the caps must be refused");
        assert_too_large(&err, cap);
        drop(client); // EOF: the server reports what it saw
        assert_eq!(
            seen_rx.await.expect("server count"),
            0,
            "no request may reach the server before the cap refusal"
        );
    }
}

// ---------------------------------------------------------------------------
// memory bounds, measured in a subprocess
// ---------------------------------------------------------------------------
//
// AGENTS.md rule 4 (enforced by the xtask token scan, which covers tests/
// too) rules out a counting global allocator, so the peak is measured the way
// `rl-p2p/tests/alloc_bounds.rs` does: each probe re-runs this binary as a
// subprocess that performs ONE exchange and reports its own resident-memory
// peak growth. The peak is `VmHWM` from `/proc/self/status`, reset to the
// current RSS by writing `5` to `/proc/self/clear_refs` right before the
// measured call: the growth is that call's high-water mark, with the
// server's pre-built replies already in the baseline and no other test in
// the process. Bytes are counted (page-granular); nothing reads a clock.

#[cfg(target_os = "linux")]
mod alloc_probe {
    use std::collections::HashMap;

    use rl_electrum::raw_tx_id;
    use serde_json::json;

    use super::*;

    /// Selects the probe in the child; unset in the normal suite.
    const ENV: &str = "RL_ELECTRUM_ALLOC_PROBE";

    /// The resident growth a history refusal may cost, in KiB (16 MiB):
    /// one reply line (at most the 8 MiB reply cap), one parsed capped
    /// history, and the entries already decoded. On `main` the 20 x 10,000
    /// burst holds all twenty parsed replies (~150 MB) and is not refused.
    const HISTORY_MAX_GROWTH_KIB: u64 = 16 * 1024;

    /// The proof probe's burst: 4,000 entries, 8,000 requests.
    const PROVE_ENTRIES: usize = 4_000;
    /// Fixed allowance for the window's replies and the burst bookkeeping.
    const PROVE_FIXED_KIB: u64 = 2 * 1024;
    /// Per-entry allowance for the proven result itself (~200 B: the
    /// `VerifiedEntry`, its 60 B raw tx, its slot and index). On `main`
    /// every request and reply `Value` stays until the burst ends
    /// (~3.5 KiB per entry with the probe's 20-sibling branches).
    const PROVE_PER_ENTRY_BYTES: u64 = 512;

    /// The client's in-flight window (`PIPELINE_WINDOW` in client.rs, not
    /// exported): the slow server collects exactly this many requests
    /// before it answers, which is what the client sends before blocking.
    const WINDOW: usize = 32;

    fn status_kib(field: &str) -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find(|l| l.starts_with(field))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("missing {field} in /proc/self/status"))
    }

    /// Reset `VmHWM` to the current RSS and return it (KiB).
    fn reset_peak() -> u64 {
        std::fs::write("/proc/self/clear_refs", "5").expect("reset VmHWM via clear_refs");
        status_kib("VmHWM:")
    }

    /// One history exchange: `addresses` scripthashes in one burst, the
    /// server listing `entries` for each.
    async fn history_probe(addresses: usize, entries: usize) -> (String, u64) {
        let (addr, listener) = bind_local().await;
        tokio::spawn(serve_histories(listener, Arc::new(history_json(entries))));
        let mut client = client_to(addr, Duration::from_secs(60)).await;
        let shs = scripthashes(addresses);
        let refs: Vec<&str> = shs.iter().map(String::as_str).collect();
        let base = reset_peak();
        let res = client.scripthash_get_histories(&refs).await;
        let peak = status_kib("VmHWM:");
        let outcome = match &res {
            Ok(h) => format!("ok:{}", h.iter().map(Vec::len).sum::<usize>()),
            Err(ElectrumError::HistoryTooLarge { cap, .. }) => format!("too_large:{cap}"),
            Err(e) => format!("err:{e}"),
        };
        (outcome, peak.saturating_sub(base))
    }

    /// "The headers we hold": one header per height from `base`.
    struct Held {
        base: u64,
        headers: Vec<BlockHeader>,
    }

    impl HeldHeaders for Held {
        fn base(&self) -> u64 {
            self.base
        }
        fn tip(&self) -> u64 {
            self.base + self.headers.len() as u64 - 1
        }
        fn header_at(&self, height: u64) -> Option<BlockHeader> {
            let i = usize::try_from(height.checked_sub(self.base)?).ok()?;
            self.headers.get(i).cloned()
        }
    }

    fn hex_of(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Answers `total` proof requests a window at a time: it collects a
    /// full window of requests before answering any ("slow"), then
    /// answers that window in reverse order. Exits on EOF.
    async fn serve_proofs_slowly(
        listener: TcpListener,
        replies: Arc<HashMap<String, (String, String)>>,
        total: usize,
    ) {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut lines = BufReader::new(read_half).lines();
        let mut window: Vec<(u64, bool, String)> = Vec::with_capacity(WINDOW);
        let mut answered = 0usize;
        while answered < total {
            let want = (total - answered).min(WINDOW);
            while window.len() < want {
                let Ok(Some(line)) = lines.next_line().await else {
                    return;
                };
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                let is_merkle = req["method"] == "blockchain.transaction.get_merkle";
                let key = req["params"][0].as_str().unwrap().to_string();
                window.push((id, is_merkle, key));
            }
            for (id, is_merkle, key) in window.drain(..).rev() {
                let (merkle, raw) = &replies[&key];
                let body = if is_merkle { merkle } else { raw };
                let head = format!(r#"{{"id":{id},"result":"#);
                if write_half.write_all(head.as_bytes()).await.is_err()
                    || write_half.write_all(body.as_bytes()).await.is_err()
                    || write_half.write_all(b"}\n").await.is_err()
                {
                    return;
                }
            }
            answered += want;
        }
        while let Ok(Some(_)) = lines.next_line().await {}
    }

    /// One proof burst of `n` entries above the store's base, each in its
    /// own held block: a unique 60 B raw tx under a 20-sibling branch whose
    /// fold IS that header's merkle root, so every entry proves. The
    /// outcome is `ok:n` only when every entry comes back proven, in
    /// history order, its raw tx re-hashing to its txid.
    async fn prove_probe(n: usize) -> (String, u64) {
        const BASE: u64 = 1_000;
        let mut headers = Vec::with_capacity(n);
        let mut history = Vec::with_capacity(n);
        let mut replies: HashMap<String, (String, String)> = HashMap::with_capacity(n);
        for k in 0..n {
            let mut raw = vec![0u8; 60];
            raw[..8].copy_from_slice(&(k as u64).to_le_bytes());
            let txid = raw_tx_id(&raw);
            let branch: Vec<Hash256> = (0..20u32)
                .map(|l| Hash256::of(&[(k as u32).to_le_bytes(), l.to_le_bytes()].concat()))
                .collect();
            let pos = (k as u64 * 7_919) % (1 << 20);
            let h = BASE + k as u64;
            headers.push(BlockHeader {
                version: 1,
                prev_block: Hash256::of(b"prev"),
                merkle_root: fold_branch(&txid, pos, &branch),
                time: k as u32,
                bits: 0,
                nonce: 0,
            });
            history.push(HistoryEntry {
                tx_hash: txid,
                height: h as i64,
            });
            let merkle = json!({
                "block_height": h,
                "pos": pos,
                "merkle": branch.iter().map(|b| b.to_display_hex()).collect::<Vec<_>>(),
            })
            .to_string();
            replies.insert(
                txid.to_display_hex(),
                (merkle, json!(hex_of(&raw)).to_string()),
            );
        }
        let store = Held {
            base: BASE,
            headers,
        };
        let anchor = CheckpointAnchor {
            height: 0,
            root: Hash256::of(b"anchor"),
        };
        let (addr, listener) = bind_local().await;
        tokio::spawn(serve_proofs_slowly(listener, Arc::new(replies), 2 * n));
        let mut client = client_to(addr, Duration::from_secs(60)).await;
        let base = reset_peak();
        let res =
            VerifiedHistory::prove_many(&mut client, &store, &anchor, &[history.as_slice()]).await;
        let peak = status_kib("VmHWM:");
        let outcome = match &res {
            Ok(vhs)
                if vhs.len() == 1
                    && vhs[0].len() == n
                    && vhs[0].entries().iter().zip(&history).all(|(v, e)| {
                        v.txid == e.tx_hash
                            && v.height == e.height as u64
                            && raw_tx_id(&v.raw_tx) == v.txid
                    }) =>
            {
                format!("ok:{n}")
            }
            Ok(vhs) => format!(
                "wrong:{}",
                vhs.iter().map(VerifiedHistory::len).sum::<usize>()
            ),
            Err(e) => format!("err:{e}"),
        };
        (outcome, peak.saturating_sub(base))
    }

    /// Child half: runs the probe named by `RL_ELECTRUM_ALLOC_PROBE` and
    /// prints one `ALLOC_PROBE` line; a no-op in the normal suite.
    #[test]
    fn alloc_probe_runner() {
        let Ok(case) = std::env::var(ENV) else {
            return; // not a probe run
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (outcome, growth) = rt.block_on(async {
            match case.as_str() {
                "history_200k_one_address" => history_probe(1, 200_000).await,
                "history_20x10k" => history_probe(20, MAX_HISTORY_PER_ADDRESS).await,
                "history_90k_one_address" => history_probe(1, 90_000).await,
                "prove_window" => prove_probe(PROVE_ENTRIES).await,
                other => panic!("unknown probe {other:?}"),
            }
        });
        println!("ALLOC_PROBE {case} outcome={outcome} growth_kib={growth}");
    }

    /// Parent half: run one probe in a fresh subprocess of this binary.
    fn run_probe(case: &str) -> (String, u64) {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(&exe)
            .args([
                "electrum_bounds::alloc_probe::alloc_probe_runner",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV, case)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        // libtest prints `test <name> ... ` before the probe's own line
        // starts, so the marker may sit mid-line.
        let line = stdout
            .lines()
            .find_map(|l| l.find("ALLOC_PROBE ").map(|at| &l[at..]))
            .unwrap_or_else(|| {
                panic!(
                    "{case}: the probe printed no ALLOC_PROBE line\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        let rest = line.split(" outcome=").nth(1).unwrap();
        let (outcome, growth) = rest.split_once(" growth_kib=").unwrap();
        (outcome.to_string(), growth.trim().parse().unwrap())
    }

    /// P6-V40a (finding 041): a server listing 200,000 entries is refused
    /// as `HistoryTooLarge` within a fixed resident-memory bound, whether
    /// it lists them for one address (one ~18 MB line, past the reply cap),
    /// as 20 addresses of 10,000 (the burst cap), or as 90,000 for one
    /// address in a line under the reply cap (refused before it is
    /// parsed). On `main` the first is a generic `Malformed`; the other two
    /// are not refused and hold every parsed reply (~150 MB / ~80 MB).
    #[test]
    fn history_of_200k_entries_is_refused_within_a_fixed_memory_bound() {
        for (case, cap) in [
            ("history_200k_one_address", MAX_HISTORY_PER_ADDRESS),
            ("history_20x10k", MAX_HISTORY_PER_BURST),
            ("history_90k_one_address", MAX_HISTORY_PER_ADDRESS),
        ] {
            let (outcome, growth) = run_probe(case);
            eprintln!("{case}: outcome={outcome} growth_kib={growth}");
            assert_eq!(outcome, format!("too_large:{cap}"), "{case}");
            assert!(
                growth <= HISTORY_MAX_GROWTH_KIB,
                "{case}: the resident peak grew {growth} KiB (bound {HISTORY_MAX_GROWTH_KIB} KiB)"
            );
        }
    }

    /// P6-V40a (finding 041): a burst of 4,000 proofs against a server that
    /// holds a full window before answering (and answers it in reverse)
    /// proves every entry, in history order, with a resident peak of the
    /// window plus the proven results, not the burst's JSON. On `main`
    /// every request and reply `Value` is held until the burst ends.
    #[test]
    fn prove_burst_memory_follows_the_window_not_the_burst() {
        let (outcome, growth) = run_probe("prove_window");
        let bound = PROVE_FIXED_KIB + PROVE_ENTRIES as u64 * PROVE_PER_ENTRY_BYTES / 1024;
        eprintln!("prove_window: outcome={outcome} growth_kib={growth} bound_kib={bound}");
        assert_eq!(outcome, format!("ok:{PROVE_ENTRIES}"));
        assert!(
            growth <= bound,
            "the proof burst's resident peak grew {growth} KiB (bound {bound} KiB)"
        );
    }
}
