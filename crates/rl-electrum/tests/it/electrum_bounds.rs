//! Finding 041 bounds (P6-G04): a server — or anyone on the path, since
//! TLS accepts any certificate — must not be able to
//!
//! * overflow `fold_branch` with a 64+-sibling merkle branch (a shift past
//!   `u64`'s width panics in debug);
//! * hold a request open forever by blank lines every < the read timeout
//!   (`read_line` used to restart its bound per line);
//! * send 8 MiB replies for methods that never need them (per-method caps).
//!
//! All four suites are scripted-server / offline — none needs the live
//! harness, re-runs itself, or sets process-wide state, so they live in the
//! one integration binary (P6-E1e). Unit tests touch no network.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rl_electrum::{
    ElectrumClient, ElectrumError, Endpoint, UnprovenKind, fold_branch, verify_tx_merkle,
};
use rl_primitives::hash::Hash256;
use tokio::io::AsyncWriteExt;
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
